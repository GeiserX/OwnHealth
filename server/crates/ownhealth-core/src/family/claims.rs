//! What supports or disputes one fact of a shared ancestor, and who may see and change the ancestor
//! (migration 1530, data-gap design 7).
//!
//! A claim names one field of a shared ancestor by its [`Unit`] and says how it stands: `reported`,
//! `documented` (a file of the ancestor shows it) or `disputed`. Several claims of one field stand
//! side by side. A claim whose file the reader may not open is not shown at all, so a hidden file
//! leaks neither its name nor the existence of the claim. Writers hold the household's history head
//! (a claim write advances it) before any profile or ancestor lock, and check [`super::ancestors::can_edit`].

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use super::resolve::Unit;
use crate::error::{Error, Result};

pub const ASSERTIONS: [&str; 3] = ["reported", "documented", "disputed"];
pub const MAX_NOTE: usize = 500;

/// One open claim, as a reader of the ancestor sees it.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct Claim {
    pub id: Uuid,
    pub unit: String,
    pub assertion: String,
    pub document_id: Option<Uuid>,
    pub filename: Option<String>,
    pub note: Option<String>,
    #[serde(skip_serializing)]
    pub added_by: Option<Uuid>,
    /// The name of the account that added it; `None` once that account is closed.
    pub added_by_name: Option<String>,
    pub added_at: DateTime<Utc>,
    #[serde(skip_serializing)]
    pub added_in: i64,
}

/// The open claims of `ancestors`, keyed by ancestor, oldest first. `version` reads the claims open at
/// that history version (an as-of read); `None` reads the current ones. A claim on a file that is
/// revoked, or sensitive when `sensitive` is false, is left out.
pub async fn list(
    conn: &mut PgConnection,
    ancestors: &[Uuid],
    sensitive: bool,
    version: Option<i64>,
) -> Result<HashMap<Uuid, Vec<Claim>>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        ancestor_id: Uuid,
        #[sqlx(flatten)]
        claim: Claim,
    }
    let mut out: HashMap<Uuid, Vec<Claim>> = HashMap::new();
    if ancestors.is_empty() {
        return Ok(out);
    }
    let rows: Vec<Row> = sqlx::query_as(
        "select c.ancestor_id, c.id, c.unit, c.assertion, c.document_id, d.filename, c.note, c.added_by,
                case when u.disabled_at is null then u.display_name end as added_by_name, c.added_at, c.added_in
         from family_claim c
         left join family_ancestor_document d on d.id = c.document_id
         left join app_user u on u.id = c.added_by
         where c.ancestor_id = any($1)
           and ($3::bigint is null or c.added_in <= $3)
           and (c.withdrawn_in is null or ($3::bigint is not null and c.withdrawn_in > $3))
           and (c.document_id is null or (d.revoked_at is null and ($2 or not d.sensitivity)))
         order by c.ancestor_id, c.added_in, c.id",
    )
    .bind(ancestors)
    .bind(sensitive)
    .bind(version)
    .fetch_all(conn)
    .await?;
    for row in rows {
        out.entry(row.ancestor_id).or_default().push(row.claim);
    }
    Ok(out)
}

/// `claims` grouped by the field they name, fields in the order their first claim comes, each
/// field's claims in the order given. A reader shows one entry per field.
pub fn group_by_unit(claims: Vec<Claim>) -> Vec<(String, Vec<Claim>)> {
    let mut out: Vec<(String, Vec<Claim>)> = Vec::new();
    for c in claims {
        match out.iter_mut().find(|(unit, _)| *unit == c.unit) {
            Some((_, list)) => list.push(c),
            None => out.push((c.unit.clone(), vec![c])),
        }
    }
    out
}

/// Whether file `document` of `ancestor` is sensitive. A claim that names a sensitive file is as
/// sensitive as the file, whatever the relative's own facts are. A file of another relative is not.
pub async fn document_sensitive(conn: &mut PgConnection, ancestor: Uuid, document: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select coalesce((select sensitivity from family_ancestor_document where id = $1 and ancestor_id = $2), false)",
    )
    .bind(document)
    .bind(ancestor)
    .fetch_one(conn)
    .await?)
}

/// A new claim, checked: a known assertion, a field of the ancestor, a note of at most
/// [`MAX_NOTE`] characters, and a document when it is `documented`.
#[derive(Debug, Clone)]
pub struct ClaimIn {
    pub unit: Unit,
    pub assertion: String,
    pub document_id: Option<Uuid>,
    pub note: Option<String>,
}

impl ClaimIn {
    /// Parse the fields an editor or an agent sends. Errors name the field and what it allows.
    pub fn parse(unit: &str, assertion: &str, document_id: Option<Uuid>, note: Option<&str>) -> Result<ClaimIn> {
        let unit: Unit = unit.parse().map_err(|_| {
            Error::Invalid(
                "field: one of display_name, sex_at_birth, born, born_place, death, death_place, notes, or a condition:<slot> the relative shows".into(),
            )
        })?;
        if unit == Unit::Sensitivity {
            return Err(Error::Invalid(
                "field: sensitivity labels take no claims; name a fact of the relative".into(),
            ));
        }
        if !ASSERTIONS.contains(&assertion) {
            return Err(Error::Invalid(
                "assertion: one of reported, documented, disputed".into(),
            ));
        }
        if assertion == "documented" && document_id.is_none() {
            return Err(Error::Invalid(
                "document: a documented claim names the relative's file that shows it".into(),
            ));
        }
        let note = note.map(str::trim).filter(|n| !n.is_empty()).map(str::to_string);
        if note.as_ref().is_some_and(|n| n.chars().count() > MAX_NOTE) {
            return Err(Error::Invalid(format!("note: at most {MAX_NOTE} characters")));
        }
        Ok(ClaimIn {
            unit,
            assertion: assertion.to_string(),
            document_id,
            note,
        })
    }
}

/// The fields a claim may name now: every resolved fact of the ancestor except its labels.
pub fn claimable(facts: &BTreeMap<Unit, Value>) -> impl Iterator<Item = &Unit> {
    facts.keys().filter(|u| **u != Unit::Sensitivity)
}

/// Add `claim` to `ancestor`, or return the open claim that already says the same. The caller holds
/// the history head and the ancestor lock, and has checked that `actor` may edit and that the field
/// is one the ancestor shows. The document must be the ancestor's own, not revoked, and not
/// sensitive unless `sensitive`.
pub async fn add(
    conn: &mut PgConnection,
    ancestor: Uuid,
    claim: &ClaimIn,
    actor: Option<Uuid>,
    review_item: Option<Uuid>,
    sensitive: bool,
) -> Result<Uuid> {
    if let Some(doc) = claim.document_id {
        let opens: bool = sqlx::query_scalar(
            "select exists (select 1 from family_ancestor_document
                            where id = $1 and ancestor_id = $2 and revoked_at is null and ($3 or not sensitivity))",
        )
        .bind(doc)
        .bind(ancestor)
        .bind(sensitive)
        .fetch_one(&mut *conn)
        .await?;
        if !opens {
            return Err(Error::NotFound(
                "document: not a file of this relative you can open".into(),
            ));
        }
    }
    let unit = claim.unit.to_string();
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select id from family_claim where ancestor_id = $1 and unit = $2 and assertion = $3
           and document_id is not distinct from $4 and withdrawn_in is null",
    )
    .bind(ancestor)
    .bind(&unit)
    .bind(&claim.assertion)
    .bind(claim.document_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(id) = existing {
        return Ok(id);
    }
    Ok(sqlx::query_scalar(
        "insert into family_claim (ancestor_id, unit, assertion, document_id, note, added_by, review_item_id)
         values ($1, $2, $3, $4, $5, $6, $7) returning id",
    )
    .bind(ancestor)
    .bind(&unit)
    .bind(&claim.assertion)
    .bind(claim.document_id)
    .bind(&claim.note)
    .bind(actor)
    .bind(review_item)
    .fetch_one(conn)
    .await?)
}

/// Withdraw open claim `claim` of `ancestor`. A claim already withdrawn, of another ancestor, or on a
/// file the caller cannot open is unknown. The caller holds the history head and the ancestor lock.
pub async fn withdraw(
    conn: &mut PgConnection,
    ancestor: Uuid,
    claim: Uuid,
    actor: Option<Uuid>,
    sensitive: bool,
) -> Result<()> {
    let done = sqlx::query(
        "update family_claim c set withdrawn_by = $3, withdrawn_at = clock_timestamp()
         where c.id = $1 and c.ancestor_id = $2 and c.withdrawn_in is null
           and (c.document_id is null or exists (
             select 1 from family_ancestor_document d
             where d.id = c.document_id and d.revoked_at is null and ($4 or not d.sensitivity)))",
    )
    .bind(claim)
    .bind(ancestor)
    .bind(actor)
    .bind(sensitive)
    .execute(conn)
    .await?;
    if done.rows_affected() != 1 {
        return Err(Error::NotFound(
            "claim: no open claim of this relative with that ID".into(),
        ));
    }
    Ok(())
}

/// The resolved facts of the shared relative `member` at `at`, for a reader that already read
/// `member` through [`super::gate`] (it passed the relative's link and sensitivity checks there).
/// `None` for a local relative, or one whose ancestor did not exist yet at `at`.
pub async fn facts_of(
    conn: &mut PgConnection,
    member: &super::Member,
    at: super::shared::At,
) -> Result<Option<super::resolve::Resolved>> {
    let Some(ancestor) = member.ancestor_id else {
        return Ok(None);
    };
    Ok(super::shared::resolved_at(conn, &[ancestor], at)
        .await?
        .remove(&ancestor)
        .map(|(resolved, _)| resolved))
}

// ------------------------------------------------------------ who and when ----

/// A person who may edit a shared ancestor.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct Editor {
    pub user_id: Uuid,
    pub display_name: String,
    pub creator: bool,
}

/// Who may edit `ancestor` now: exactly the people [`super::ancestors::can_edit`] lets edit it (its
/// creator and the listed editors, open accounts, each while they hold the relative). When the
/// creator's account is closed nobody edits it, so the list is empty.
pub async fn editors(conn: &mut PgConnection, ancestor: Uuid) -> Result<Vec<Editor>> {
    super::ancestors::editors(conn, ancestor).await
}

/// The creator of `ancestor`, when that account is open.
pub async fn creator(conn: &mut PgConnection, ancestor: Uuid) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "select a.created_by from family_ancestor a join app_user u on u.id = a.created_by
         where a.id = $1 and u.disabled_at is null",
    )
    .bind(ancestor)
    .fetch_optional(conn)
    .await?)
}

/// A profile whose family history shows `ancestor` now.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Descendant {
    pub member_id: Uuid,
    pub profile_id: Uuid,
    pub relationship: String,
    /// The login of the profile, when it has one.
    pub user_id: Option<Uuid>,
}

pub async fn descendants(conn: &mut PgConnection, ancestor: Uuid) -> Result<Vec<Descendant>> {
    Ok(sqlx::query_as(
        "select v.member_id, v.profile_id, v.relationship, p.user_id
         from family_link_visible v
         join family_ancestor a on a.id = v.ancestor_id
         join profile p on p.id = v.profile_id and p.household_id = a.household_id
         where v.ancestor_id = $1 order by p.display_name, p.id",
    )
    .bind(ancestor)
    .fetch_all(conn)
    .await?)
}

/// One operation of a change set, as the history shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryOp {
    pub field: String,
    pub op: String,
    pub value: Option<Value>,
}

/// One change set of a shared ancestor: what a person (or a reviewed proposal) changed at once.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryEntry {
    pub change_set: Uuid,
    /// The first sequence number of the set; the next page starts before it.
    pub seq: i64,
    pub at: DateTime<Utc>,
    #[serde(skip_serializing)]
    pub actor: Option<Uuid>,
    pub by: Option<String>,
    pub reason: Option<String>,
    pub reviewed: bool,
    pub ops: Vec<HistoryOp>,
}

/// The change sets of `ancestor`, newest first, at most `limit`, those before `before` (a `seq` of an
/// earlier page). `version` keeps the changes recorded at or before that history version (an as-of
/// read). Sensitivity labels show as a label change, never hidden: a reader of the ancestor
/// already passed its sensitivity check.
pub async fn history(
    conn: &mut PgConnection,
    ancestor: Uuid,
    before: Option<i64>,
    version: Option<i64>,
    limit: i64,
) -> Result<Vec<HistoryEntry>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        change_set: Uuid,
        first: i64,
        recorded_at: DateTime<Utc>,
        actor_id: Option<Uuid>,
        by: Option<String>,
        reason: Option<String>,
        reviewed: bool,
        unit: String,
        op: String,
        value: Option<Value>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "with sets as (
           select change_set, min(seq) as first from family_authored_change
           where ancestor_id = $1 and ($4::bigint is null or recorded_in <= $4) group by change_set
           having $2::bigint is null or min(seq) < $2
           order by min(seq) desc limit $3
         )
         select c.change_set, s.first, c.recorded_at, c.actor_id,
                case when u.disabled_at is null then u.display_name end as by,
                c.reason, c.review_item_id is not null as reviewed, c.unit, c.op, c.value
         from sets s join family_authored_change c on c.change_set = s.change_set and c.ancestor_id = $1
              and ($4::bigint is null or c.recorded_in <= $4)
         left join app_user u on u.id = c.actor_id
         order by s.first desc, c.seq",
    )
    .bind(ancestor)
    .bind(before)
    .bind(limit)
    .bind(version)
    .fetch_all(conn)
    .await?;
    let mut out: Vec<HistoryEntry> = Vec::new();
    for r in rows {
        if out.last().is_none_or(|e| e.change_set != r.change_set) {
            out.push(HistoryEntry {
                change_set: r.change_set,
                seq: r.first,
                at: r.recorded_at,
                actor: r.actor_id,
                by: r.by.clone(),
                reason: r.reason.clone(),
                reviewed: r.reviewed,
                ops: Vec::new(),
            });
        }
        let entry = out.last_mut().expect("pushed above");
        entry.reviewed |= r.reviewed;
        entry.ops.push(HistoryOp {
            field: r.unit,
            op: r.op,
            value: r.value,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(unit: &str, assertion: &str) -> String {
        ClaimIn::parse(unit, assertion, None, None)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default()
    }

    #[test]
    fn a_claim_names_its_field_and_assertion_plainly() {
        assert!(ClaimIn::parse("born", "reported", None, None).is_ok());
        assert!(ClaimIn::parse("condition:text:lung cancer", "disputed", None, Some(" a letter ")).is_ok());
        let e = error("born", "maybe");
        assert!(e.contains("reported, documented, disputed"), "{e}");
        let e = error("eye_colour", "reported");
        assert!(e.starts_with("field:"), "{e}");
        let e = error("sensitivity", "reported");
        assert!(e.contains("sensitivity"), "{e}");
        let e = error("death", "documented");
        assert!(e.starts_with("document:"), "{e}");
        let long = "x".repeat(MAX_NOTE + 1);
        assert!(ClaimIn::parse("born", "reported", None, Some(&long)).is_err());
        let blank = ClaimIn::parse("born", "reported", None, Some("  "))
            .ok()
            .map(|c| c.note);
        assert_eq!(blank, Some(None), "a blank note is no note");
    }

    #[test]
    fn claims_on_one_field_make_one_entry() {
        let claim = |unit: &str, assertion: &str| Claim {
            id: Uuid::new_v4(),
            unit: unit.into(),
            assertion: assertion.into(),
            document_id: None,
            filename: None,
            note: None,
            added_by: None,
            added_by_name: None,
            added_at: Utc::now(),
            added_in: 1,
        };
        let grouped = group_by_unit(vec![
            claim("born_place", "documented"),
            claim("notes", "reported"),
            claim("born_place", "disputed"),
        ]);
        let shape: Vec<(String, Vec<String>)> = grouped
            .into_iter()
            .map(|(unit, list)| (unit, list.into_iter().map(|c| c.assertion).collect()))
            .collect();
        assert_eq!(
            shape,
            [
                (
                    "born_place".to_string(),
                    vec!["documented".to_string(), "disputed".to_string()]
                ),
                ("notes".to_string(), vec!["reported".to_string()]),
            ]
        );
    }
}
