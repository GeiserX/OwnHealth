//! A person withdraws one genome finding known to be wrong: a lab artefact, or a call a clinical test
//! refuted. The facts file and its rows stay as imported (they are immutable); the withdrawal lives
//! beside them in `genome_finding_withdrawal`, keyed by profile and the deterministic fact id, so a
//! re-import of the same OwnGenome output keeps the finding withdrawn. A withdrawn finding leaves every
//! read built on [`crate::findings::visible_rows`]: the Genome page, the PGx grid, the drug check, the
//! couple screen, variant lookups' `cited_by_findings`, the summary and MCP. The page lists it apart,
//! with its reason, and the person can restore it. Both acts are audited by the caller.

use chrono::{DateTime, Utc};
use ownhealth_core::{Error, Result};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::findings::{FindingRow, rows_withdrawn, visible_rows};

/// The longest reason kept, in characters (the cap of every free-text field of the facts file).
pub const REASON_MAX: usize = 2000;

/// Whether this database holds the withdrawal table. A backup check builds each profile's state on the
/// restored dump before any migration runs, so a dump from before migration 0302 has no such table; in
/// it nothing is withdrawn. Pass the answer to [`not_withdrawn_sql`] and [`withdrawn_sql`].
pub async fn on_file(conn: &mut PgConnection) -> Result<bool> {
    Ok(
        sqlx::query_scalar("select to_regclass('genome_finding_withdrawal') is not null")
            .fetch_one(conn)
            .await?,
    )
}

/// SQL that is true when the finding row `alias` is not withdrawn at the instant `param` (a bind such
/// as `$2`; null reads now). A withdrawal counts from its `withdrawn_at` until its `restored_at`.
/// `on_file` is [`on_file`]: without the table every row is not withdrawn.
pub fn not_withdrawn_sql(alias: &str, param: &str, on_file: bool) -> String {
    if !on_file {
        return "true".into();
    }
    format!("not {}", withdrawn_sql(alias, param, on_file))
}

/// SQL that is true when the finding row `alias` is withdrawn at the instant `param`. `on_file` is
/// [`on_file`]: without the table no row is withdrawn.
pub fn withdrawn_sql(alias: &str, param: &str, on_file: bool) -> String {
    if !on_file {
        return "false".into();
    }
    format!(
        "exists (select 1 from genome_finding_withdrawal w where w.profile_id = {alias}.profile_id \
         and w.fact_id = {alias}.fact_id and w.withdrawn_at <= coalesce(cast({param} as timestamptz), now()) \
         and (w.restored_at is null or w.restored_at > coalesce(cast({param} as timestamptz), now())))"
    )
}

/// The reason as stored: trimmed, 1 to [`REASON_MAX`] characters, no control characters other than a
/// line break or a tab.
pub fn clean_reason(raw: &str) -> Result<String> {
    let reason = raw.trim();
    if reason.is_empty() {
        return Err(Error::Invalid("reason: say why the finding is wrong".into()));
    }
    if reason.chars().count() > REASON_MAX {
        return Err(Error::Invalid(format!("reason: at most {REASON_MAX} characters")));
    }
    if reason.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return Err(Error::Invalid("reason: control characters are not allowed".into()));
    }
    Ok(reason.to_string())
}

fn check_fact_id(fact_id: &str) -> Result<()> {
    let ok = fact_id.len() == 18
        && fact_id.starts_with("f_")
        && fact_id[2..]
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if ok {
        Ok(())
    } else {
        Err(Error::NotFound(format!(
            "{fact_id}: not a genome finding of this profile"
        )))
    }
}

/// Withdraw the profile's finding `fact_id` with `reason`. The finding must be on file now and not
/// withdrawn already (409). Returns the withdrawal as the page lists it.
pub async fn withdraw(
    conn: &mut PgConnection,
    profile_id: Uuid,
    fact_id: &str,
    reason: &str,
    actor: Option<Uuid>,
) -> Result<Value> {
    check_fact_id(fact_id)?;
    let reason = clean_reason(reason)?;
    let rows = visible_rows(&mut *conn, profile_id, None).await?;
    if !rows.iter().any(|r| r.fact_id == fact_id) {
        let open: Option<i32> = sqlx::query_scalar(
            "select 1 from genome_finding_withdrawal where profile_id = $1 and fact_id = $2 and restored_at is null",
        )
        .bind(profile_id)
        .bind(fact_id)
        .fetch_optional(&mut *conn)
        .await?;
        return Err(match open {
            Some(_) => Error::Lifecycle(format!("{fact_id}: this finding is already withdrawn")),
            None => Error::NotFound(format!("{fact_id}: not a genome finding of this profile")),
        });
    }
    let at: DateTime<Utc> = sqlx::query_scalar(
        "insert into genome_finding_withdrawal (profile_id, fact_id, reason, withdrawn_by) \
         values ($1, $2, $3, $4) returning withdrawn_at",
    )
    .bind(profile_id)
    .bind(fact_id)
    .bind(&reason)
    .bind(actor)
    .fetch_one(&mut *conn)
    .await?;
    Ok(json!({"fact_id": fact_id, "reason": reason, "withdrawn_at": at.to_rfc3339()}))
}

/// Restore the profile's withdrawn finding `fact_id`: it shows again everywhere. 404 when it is not
/// withdrawn now.
pub async fn restore(conn: &mut PgConnection, profile_id: Uuid, fact_id: &str, actor: Option<Uuid>) -> Result<Value> {
    check_fact_id(fact_id)?;
    let at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "update genome_finding_withdrawal set restored_at = greatest(now(), withdrawn_at), restored_by = $3 \
         where profile_id = $1 and fact_id = $2 and restored_at is null returning restored_at",
    )
    .bind(profile_id)
    .bind(fact_id)
    .bind(actor)
    .fetch_optional(&mut *conn)
    .await?;
    match at {
        Some(at) => Ok(json!({"fact_id": fact_id, "restored_at": at.to_rfc3339()})),
        None => Err(Error::NotFound(format!("{fact_id}: this finding is not withdrawn"))),
    }
}

/// One withdrawn finding as the page lists it: what it said and why it was withdrawn.
fn listed(r: &FindingRow, reason: &str, at: &DateTime<Utc>) -> Value {
    let fact = &r.fact.0;
    let value = fact.get("value").cloned().unwrap_or(Value::Null);
    json!({
        "fact_id": r.fact_id,
        "category": r.category,
        "gene": r.gene,
        "rsid": r.rsid,
        "hgvs": r.hgvs,
        "diplotype": r.diplotype,
        "phenotype": r.phenotype,
        "zygosity": r.zygosity,
        "condition": fact.get("condition").cloned().unwrap_or(Value::Null),
        "value": value,
        "evidence": r.evidence,
        "confidence": r.confidence,
        "src": r.src_id,
        "reason": reason,
        "withdrawn_at": at.to_rfc3339(),
    })
}

/// The profile's findings withdrawn now, newest withdrawal first, each once. Rows the gate withholds
/// (`withheld`: sensitive or the minor rule) are counted, not listed.
pub async fn list_withdrawn(
    conn: &mut PgConnection,
    profile_id: Uuid,
    withheld: impl Fn(&FindingRow) -> bool,
) -> Result<(Vec<Value>, usize)> {
    let reasons: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
        "select fact_id, reason, withdrawn_at from genome_finding_withdrawal \
         where profile_id = $1 and restored_at is null order by withdrawn_at desc, fact_id",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    let rows = rows_withdrawn(&mut *conn, profile_id).await?;
    let mut out = Vec::new();
    let mut hidden = 0;
    for (fact_id, reason, at) in &reasons {
        // The newest source of the finding speaks for it, as on the page.
        let Some(row) = rows
            .iter()
            .filter(|r| &r.fact_id == fact_id)
            .max_by_key(|r| r.imported_at)
        else {
            continue;
        };
        if withheld(row) {
            hidden += 1;
        } else {
            out.push(listed(row, reason, at));
        }
    }
    Ok((out, hidden))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_is_said_and_short() {
        assert_eq!(
            clean_reason("  a lab artefact, Sanger negative \n").ok().as_deref(),
            Some("a lab artefact, Sanger negative")
        );
        assert!(clean_reason("   ").is_err());
        assert!(clean_reason(&"x".repeat(REASON_MAX + 1)).is_err());
        assert!(clean_reason(&"x".repeat(REASON_MAX)).is_ok());
        assert!(clean_reason("bad\u{0007}bell").is_err());
        assert!(clean_reason("two\nlines\tand a tab").is_ok());
    }

    #[test]
    fn a_fact_id_has_its_shape() {
        assert!(check_fact_id("f_0123456789abcdef").is_ok());
        for bad in [
            "f_0123456789ABCDEF",
            "f_0123",
            "g_0123456789abcdef",
            "f_0123456789abcdeg",
            "f_0123456789abcdef0",
        ] {
            assert!(check_fact_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_sql_reads_the_withdrawal_at_the_instant_asked() {
        let sql = not_withdrawn_sql("f", "$2", true);
        assert!(sql.starts_with("not exists"));
        assert!(sql.contains("w.fact_id = f.fact_id"));
        assert!(sql.contains("coalesce(cast($2 as timestamptz), now())"));
        // A dump from before the table: nothing is withdrawn, and the table is not named.
        assert_eq!(not_withdrawn_sql("f", "$2", false), "true");
        assert_eq!(withdrawn_sql("f", "$2", false), "false");
    }
}
