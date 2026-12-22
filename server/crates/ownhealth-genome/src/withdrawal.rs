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
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::findings::{FindingRow, dedupe, finding_out, rows_withdrawn, visible_rows};

/// The longest reason kept, in characters (the cap of every free-text field of the facts file).
pub const REASON_MAX: usize = 2000;

/// Advisory lock classid every withdrawal and restore takes in shared mode, with `objid =
/// pg_catalog.hashtext(profile_id::text)`, before it stamps `withdrawn_at` or `restored_at` with
/// `clock_timestamp()`. MCP pins a first page's cutoff before the start of any such writer in flight
/// on the profile, so a withdrawal that commits after the first page always stamps later than that
/// cutoff and [`changed_since`] refuses the next page.
pub const WRITE_LOCK_CLASSID: i32 = 0x4f48_4757; // "OHGW"

/// Mark this transaction as an in-flight withdrawal writer of `profile_id` (see [`WRITE_LOCK_CLASSID`]).
async fn claim_write(conn: &mut PgConnection, profile_id: Uuid) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock_shared($1, pg_catalog.hashtext($2::text))")
        .bind(WRITE_LOCK_CLASSID)
        .bind(profile_id)
        .execute(conn)
        .await?;
    Ok(())
}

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

/// SQL that is true when the ClinVar event `event` (a `genome_event` alias) rests on a finding the person
/// withdrew at the instant `param` (null: now). An event the comparison tied to a finding (its `fact_id`,
/// or `old.fact_id` for an event from before migration 1897) rests on that finding alone: a withdrawn
/// sibling that cites the same ClinVar record does not take it away. An event tied to no finding rests on
/// the dataset's findings that cite its ClinVar variation, and only while every one of them is withdrawn,
/// as the comparison holds back a record only withdrawn findings name. Such an event leaves every reader,
/// REST and MCP, as the finding left every other read, and comes back with a restore.
pub fn withdrawn_event_sql(event: &str, param: &str, on_file: bool) -> String {
    if !on_file {
        return "false".into();
    }
    let fact = format!("coalesce({event}.fact_id, {event}.old ->> 'fact_id')");
    let known_sites = format!(
        "(select chrom, pos, ref_allele, alt_allele from clinvar_carried \
         where dataset_id = {event}.dataset_id and variation_id = {event}.variation_id \
         and chrom is not null and pos is not null and ref_allele is not null and alt_allele is not null \
         union all \
         select chrom, pos, ref_allele, alt_allele from clinvar_withdrawn_baseline \
         where dataset_id = {event}.dataset_id and variation_id = {event}.variation_id \
         and chrom is not null and pos is not null and ref_allele is not null and alt_allele is not null)"
    );
    let norm_chrom = |expr: &str| {
        format!(
            "case when regexp_replace(upper(btrim({expr})), '^CHR', '') = 'MT' then 'M' \
             else regexp_replace(regexp_replace(upper(btrim({expr})), '^CHR', ''), '^0+([0-9]+)$', '\\1') end"
        )
    };
    let site_match = format!(
        "exists (select 1 from {known_sites} ks \
         cross join lateral (select \
           upper(btrim(coalesce(v ->> 'ref', ''))) as vr, \
           upper(btrim(coalesce(v ->> 'alt', ''))) as va, \
           upper(btrim(ks.ref_allele)) as kr, \
           upper(btrim(ks.alt_allele)) as ka) raw_a \
         cross join lateral (select \
           (select max(n) from generate_series(0, greatest(0, least(length(raw_a.vr), length(raw_a.va)) - 1)) as n \
            where right(raw_a.vr, n) = right(raw_a.va, n)) as vk, \
           (select max(n) from generate_series(0, greatest(0, least(length(raw_a.kr), length(raw_a.ka)) - 1)) as n \
            where right(raw_a.kr, n) = right(raw_a.ka, n)) as kk) trim_k \
         where {v_chrom} = {ks_chrom} \
         and coalesce(v ->> 'pos', '') ~ '^[0-9]+$' and (v ->> 'pos')::bigint = ks.pos \
         and left(raw_a.vr, length(raw_a.vr) - trim_k.vk) = left(raw_a.kr, length(raw_a.kr) - trim_k.kk) \
         and left(raw_a.va, length(raw_a.va) - trim_k.vk) = left(raw_a.ka, length(raw_a.ka) - trim_k.kk))",
        v_chrom = norm_chrom("coalesce(v ->> 'chrom', '')"),
        ks_chrom = norm_chrom("ks.chrom"),
    );
    let cites = |f: &str| {
        // When a site for the event's variation_id is known in this dataset (from clinvar_carried
        // or clinvar_withdrawn_baseline), require a verified site-and-allele match using the
        // comparison's trim_alleles normalisation, never gene alone. Keep the gene fallback only
        // when no site is known (legacy pre-1899 data has no other link).
        format!(
            "exists (select 1 from jsonb_array_elements(case when jsonb_typeof({f}.fact -> 'variants') = 'array' \
             then {f}.fact -> 'variants' else '[]'::jsonb end) v where \
             v ->> 'clinvar_variation_id' = {event}.variation_id::text \
             or (v ->> 'clinvar_variation_id' is null \
             and coalesce(v -> 'genotype' ->> 'call_state', '') = 'alt' \
             and ({site_match} \
             or (not exists (select 1 from {known_sites} ks) \
             and {event}.gene is not null \
             and upper(coalesce({f}.gene, '')) = upper({event}.gene)))))"
        )
    };
    format!(
        "case when {fact} is not null then exists (select 1 from genome_finding gw \
         where gw.dataset_id = {event}.dataset_id and gw.profile_id = {event}.profile_id and gw.fact_id = {fact} \
         and {gw_out}) \
         else exists (select 1 from genome_finding gw where gw.dataset_id = {event}.dataset_id \
         and gw.profile_id = {event}.profile_id and {gw_cites} and {gw_out}) \
         and not exists (select 1 from genome_finding gn where gn.dataset_id = {event}.dataset_id \
         and gn.profile_id = {event}.profile_id and gn.status in ('current', 'superseded') and {gn_cites} \
         and not {gn_out}) end",
        gw_out = withdrawn_sql("gw", param, on_file),
        gn_out = withdrawn_sql("gn", param, on_file),
        gw_cites = cites("gw"),
        gn_cites = cites("gn"),
    )
}

/// Whether a withdrawal of the profile began or ended after `at`. A paged read pinned at `at` then no
/// longer holds the findings the person allows now: its next page is refused rather than resumed.
/// `at` must be pinned before every withdrawal writer in flight (see [`WRITE_LOCK_CLASSID`]); then a
/// change that commits after the read always stamps later than `at`.
pub async fn changed_since(conn: &mut PgConnection, profile_id: Uuid, at: DateTime<Utc>) -> Result<bool> {
    if !on_file(&mut *conn).await? {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "select exists (select 1 from genome_finding_withdrawal where profile_id = $1 \
         and (withdrawn_at > $2 or restored_at > $2))",
    )
    .bind(profile_id)
    .bind(at)
    .fetch_one(conn)
    .await?)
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
/// withdrawn already (409, also when a concurrent withdrawal wins). Returns the withdrawal with its id,
/// which a restore names.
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
    // The stamp is taken under the writer lock and at the statement's own instant, never the
    // transaction's start, so a paged read pinned before this writer sees it as a later change.
    let mut tx = conn.begin().await?;
    claim_write(&mut tx, profile_id).await?;
    let (id, at): (Uuid, DateTime<Utc>) = sqlx::query_as(
        "insert into genome_finding_withdrawal (profile_id, fact_id, reason, withdrawn_by, withdrawn_at) \
         values ($1, $2, $3, $4, clock_timestamp()) returning id, withdrawn_at",
    )
    .bind(profile_id)
    .bind(fact_id)
    .bind(&reason)
    .bind(actor)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| {
        // Two withdrawals raced past the check above; the open-withdrawal index kept the first.
        let raced = matches!(&e, sqlx::Error::Database(d) if d.code().as_deref() == Some("23505"));
        if raced {
            Error::Lifecycle(format!("{fact_id}: this finding is already withdrawn"))
        } else {
            e.into()
        }
    })?;
    tx.commit().await?;
    Ok(json!({"fact_id": fact_id, "withdrawal_id": id, "reason": reason, "withdrawn_at": at.to_rfc3339()}))
}

/// Keep a finding withdrawn when a later file only respells its gene (`C9ORF72`, then `C9orf72`): its id
/// changes with the spelling, so the open withdrawal is entered for the new id too, with its reason and
/// author. An id with a withdrawal of its own, open or restored, keeps it: a restore is never undone here.
pub(crate) async fn carry_to_respelled(conn: &mut PgConnection, profile_id: Uuid, facts: &[&Value]) -> Result<()> {
    for fact in facts {
        let others = crate::schema::respelled_ids(fact);
        let Some(fact_id) = fact.get("id").and_then(Value::as_str).filter(|_| !others.is_empty()) else {
            continue;
        };
        let from: Option<Uuid> = sqlx::query_scalar(
            "select id from genome_finding_withdrawal where profile_id = $1 and fact_id = any($2) \
             and restored_at is null and not exists (select 1 from genome_finding_withdrawal o \
             where o.profile_id = $1 and o.fact_id = $3) order by withdrawn_at limit 1",
        )
        .bind(profile_id)
        .bind(&others)
        .bind(fact_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(from) = from else { continue };
        claim_write(&mut *conn, profile_id).await?;
        sqlx::query(
            "insert into genome_finding_withdrawal (profile_id, fact_id, reason, withdrawn_by, withdrawn_at) \
             select profile_id, $2, reason, withdrawn_by, clock_timestamp() from genome_finding_withdrawal \
             where id = $1 and restored_at is null on conflict do nothing",
        )
        .bind(from)
        .bind(fact_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Restore the profile's withdrawn finding `fact_id`: it shows again everywhere. `withdrawal_id` names
/// the withdrawal the person reviewed; when it is no longer the open one (restored meanwhile, perhaps
/// withdrawn again with another reason) nothing changes and the answer is 409, so a restore never ends a
/// withdrawal nobody reviewed. 404 when the finding is not withdrawn now.
pub async fn restore(
    conn: &mut PgConnection,
    profile_id: Uuid,
    fact_id: &str,
    withdrawal_id: Uuid,
    actor: Option<Uuid>,
) -> Result<Value> {
    check_fact_id(fact_id)?;
    // stamped as a withdrawal is: under the writer lock, at the statement's own instant
    let mut tx = conn.begin().await?;
    claim_write(&mut tx, profile_id).await?;
    let at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "update genome_finding_withdrawal set restored_at = greatest(clock_timestamp(), withdrawn_at), \
         restored_by = $4 where id = $3 and profile_id = $1 and fact_id = $2 and restored_at is null \
         returning restored_at",
    )
    .bind(profile_id)
    .bind(fact_id)
    .bind(withdrawal_id)
    .bind(actor)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    if let Some(at) = at {
        return Ok(json!({"fact_id": fact_id, "withdrawal_id": withdrawal_id, "restored_at": at.to_rfc3339()}));
    }
    let open: Option<i32> = sqlx::query_scalar(
        "select 1 from genome_finding_withdrawal where profile_id = $1 and fact_id = $2 and restored_at is null",
    )
    .bind(profile_id)
    .bind(fact_id)
    .fetch_optional(&mut *conn)
    .await?;
    Err(match open {
        Some(_) => Error::Lifecycle(format!(
            "{fact_id}: this finding was withdrawn again since you looked; reload to see why"
        )),
        None => Error::NotFound(format!("{fact_id}: this finding is not withdrawn")),
    })
}

/// One withdrawn finding as the page lists it: what it said and why it was withdrawn. Its value and
/// PRS status are those of [`finding_out`], so a PRS outside its validated coverage stays refused here too.
fn listed(r: &FindingRow, id: Uuid, reason: &str, at: &DateTime<Utc>) -> Value {
    let fact = &r.fact.0;
    let out = finding_out(r);
    let value = out.get("value").cloned().unwrap_or(Value::Null);
    json!({
        "withdrawal_id": id,
        "prs": out.get("prs").cloned().unwrap_or(Value::Null),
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
    let reasons: Vec<(Uuid, String, String, DateTime<Utc>)> = sqlx::query_as(
        "select id, fact_id, reason, withdrawn_at from genome_finding_withdrawal \
         where profile_id = $1 and restored_at is null order by withdrawn_at desc, fact_id",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    let rows = dedupe(rows_withdrawn(&mut *conn, profile_id).await?);
    let mut out = Vec::new();
    let mut hidden = 0;
    for (id, fact_id, reason, at) in &reasons {
        // The effective source of the finding speaks for it, as on the page.
        let Some(row) = rows.iter().find(|r| &r.fact_id == fact_id) else {
            continue;
        };
        if withheld(row) {
            hidden += 1;
        } else {
            out.push(listed(row, *id, reason, at));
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
