//! One lifecycle for every fact: provisional -> current -> superseded | retracted (`core/lifecycle.py`).
//!
//! Rows are immutable (a trigger enforces it). A correction inserts a new row with
//! `supersedes = old.id`; the old row only changes `status`, `status_reason` and `superseded_at`,
//! once. `superseded_at` is set for both superseded and retracted rows: it is when the row left the
//! current view.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use sqlx::AssertSqlSafe;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::pyjson::row_to_json;

pub const LIFECYCLE_TABLES: [&str; 16] = [
    "observation",
    "condition",
    "medication_statement",
    "allergy",
    "immunization",
    "procedure",
    "encounter",
    "note",
    "genome_finding",
    "family_member",
    "appointment",
    "supplement_plan",
    "cycle_entry",
    "cycle_interval",
    "dose_event",
    "pregnancy_episode",
];

/// The table name, once checked against `LIFECYCLE_TABLES` (it goes into SQL text).
fn checked(table: &str) -> Result<&'static str> {
    LIFECYCLE_TABLES
        .iter()
        .find(|t| **t == table)
        .copied()
        .ok_or_else(|| Error::Lifecycle(format!("{table} has no lifecycle")))
}

/// Lock a row that may still change (provisional or current) and return it.
pub async fn lock_current(conn: &mut PgConnection, table: &str, row_id: Uuid) -> Result<Map<String, Value>> {
    let t = checked(table)?;
    let row = sqlx::query(AssertSqlSafe(format!("select * from {t} where id = $1 for update")))
        .bind(row_id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| Error::Lifecycle(format!("{t} {row_id} not found")))?;
    let row = row_to_json(&row)?;
    let status = row
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if status != "provisional" && status != "current" {
        return Err(Error::Lifecycle(format!(
            "{t} {row_id} is {status}; only provisional or current rows change"
        )));
    }
    Ok(row)
}

/// End a version that a new one replaces. Refused when a newer version has upgraded the database: the
/// new version could miss a column this process does not know (#530).
pub async fn mark_superseded(conn: &mut PgConnection, table: &str, row_id: Uuid, reason: Option<&str>) -> Result<()> {
    let t = checked(table)?;
    let row = lock_current(&mut *conn, t, row_id).await?;
    if matches!(t, "cycle_entry" | "cycle_interval") {
        let profile_id = row
            .get("profile_id")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| Error::Lifecycle(format!("{t} {row_id} is missing profile_id")))?;
        crate::cycle_history::claim_write_xid(&mut *conn, profile_id).await?;
    }
    sqlx::query(AssertSqlSafe(format!(
        "update {t} set status = 'superseded', status_reason = $2, superseded_at = clock_timestamp() where id = $1"
    )))
    .bind(row_id)
    .bind(reason)
    .execute(&mut *conn)
    .await?;
    crate::migrate::refuse_newer_schema(conn).await
}

/// Withdraw a fact (entered in error, deleted by a person). Reason required; nothing is deleted.
pub async fn retract(conn: &mut PgConnection, table: &str, row_id: Uuid, reason: &str) -> Result<()> {
    retract_for_new_row(conn, table, row_id, reason).await?;
    Ok(())
}

/// Withdraw a fact for a row that this transaction stores in its place, and return the moment it ends. The new row must
/// start at that moment ([`CommitOptions::recorded_at`](crate::observations::CommitOptions)), so that every past moment
/// shows one of them. The start of the transaction is no such moment: it can lie before the row, when the transaction
/// waited for the one that stored it.
pub async fn retract_for_new_row(
    conn: &mut PgConnection,
    table: &str,
    row_id: Uuid,
    reason: &str,
) -> Result<DateTime<Utc>> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(Error::Lifecycle("a retraction needs a reason".into()));
    }
    let t = checked(table)?;
    let row = lock_current(&mut *conn, t, row_id).await?;
    if matches!(t, "cycle_entry" | "cycle_interval") {
        let profile_id = row
            .get("profile_id")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| Error::Lifecycle(format!("{t} {row_id} is missing profile_id")))?;
        crate::cycle_history::claim_write_xid(&mut *conn, profile_id).await?;
    }
    Ok(sqlx::query_scalar(AssertSqlSafe(format!(
        "update {t} set status = 'retracted', status_reason = $2, superseded_at = clock_timestamp() where id = $1 \
         returning superseded_at"
    )))
    .bind(row_id)
    .bind(reason)
    .fetch_one(conn)
    .await?)
}

/// A final report confirmed a preliminary value: provisional -> current.
pub async fn confirm_provisional(conn: &mut PgConnection, table: &str, row_id: Uuid) -> Result<()> {
    let t = checked(table)?;
    let row = lock_current(&mut *conn, t, row_id).await?;
    if row.get("status").and_then(Value::as_str) != Some("provisional") {
        return Err(Error::Lifecycle(format!("{t} {row_id} is not provisional")));
    }
    sqlx::query(AssertSqlSafe(format!(
        "update {t} set status = 'current' where id = $1"
    )))
    .bind(row_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// One version of a record, and the version the caller asked about: the same one or an earlier one.
#[derive(Debug, sqlx::FromRow)]
pub struct Version {
    pub named: Uuid,
    pub profile_id: Uuid,
    /// The category of a result; no other table has one.
    pub category: Option<String>,
    pub sensitivity: Vec<String>,
}

/// These versions and every later version of each, as stored now. The table needs a `sensitivity` column.
pub async fn versions_from(conn: &mut PgConnection, table: &str, ids: &[Uuid]) -> Result<Vec<Version>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let t = checked(table)?;
    let category = if t == "observation" { "category" } else { "null::text" };
    // `offset 0` keeps each step a lookup in the index on `supersedes`; a join here reads the whole table
    Ok(sqlx::query_as(AssertSqlSafe(format!(
        "with recursive version as ( \
           select id as named, id, profile_id, {category} as category, sensitivity from {t} where id = any($1) \
           union select v.named, n.id, n.profile_id, n.category, n.sensitivity from version v cross join lateral ( \
             select id, profile_id, {category} as category, sensitivity from {t} where supersedes = v.id offset 0) n) \
         select named, profile_id, category, sensitivity from version"
    )))
    .bind(ids)
    .fetch_all(conn)
    .await?)
}

/// Those of these versions that carry a sensitive label the caller may not read, or that a later version puts
/// one on. A label on an earlier version closes no later one: a person took it off. `reads_sensitive` says whether
/// the caller reads sensitive records of a category.
pub async fn closed_versions(
    conn: &mut PgConnection,
    table: &str,
    ids: &[Uuid],
    reads_sensitive: impl Fn(Option<&str>) -> bool,
) -> Result<HashSet<Uuid>> {
    Ok(versions_from(conn, table, ids)
        .await?
        .into_iter()
        .filter(|v| !v.sensitivity.is_empty() && !reads_sensitive(v.category.as_deref()))
        .map(|v| v.named)
        .collect())
}

/// The sensitive labels of a new version that comes from a source: first those of `old`, the version it replaces, then
/// its own. Such an update mostly comes without the labels a person or an earlier export gave the fact.
pub(crate) fn labels_kept(old: &Map<String, Value>, new: &[String]) -> Result<Vec<String>> {
    let labels = serde_json::from_value(old["sensitivity"].clone()).map_err(|e| Error::Invalid(e.to_string()))?;
    Ok(labels_added(labels, new))
}

/// `labels` and the ones of `new` that are not among them.
pub fn labels_added(mut labels: Vec<String>, new: &[String]) -> Vec<String> {
    for label in new {
        if !labels.contains(label) {
            labels.push(label.clone());
        }
    }
    labels
}

/// The version that an update of the withdrawn row `old` comes after, and its labels: `old`, or the last of the
/// updates accepted since when that one was withdrawn too. None when `old` was not withdrawn, or when one of those
/// updates is on file: a fact has one version on file.
pub(crate) async fn last_withdrawn(
    conn: &mut PgConnection,
    table: &str,
    old: Uuid,
    profile: Uuid,
) -> Result<Option<(Uuid, Vec<String>)>> {
    let t = checked(table)?;
    let mut version = old;
    loop {
        // an insert of the next version waits for this lock, or it is over and the query below finds it
        let row: Option<(String, Vec<String>)> = sqlx::query_as(AssertSqlSafe(format!(
            "select status, sensitivity from {t} where id = $1 and profile_id = $2 for update"
        )))
        .bind(version)
        .bind(profile)
        .fetch_optional(&mut *conn)
        .await?;
        let next: Option<Uuid> = sqlx::query_scalar(AssertSqlSafe(format!("select id from {t} where supersedes = $1")))
            .bind(version)
            .fetch_optional(&mut *conn)
            .await?;
        match (row, next) {
            (Some((status, _)), _) if version == old && status != "retracted" => return Ok(None),
            (Some(_), Some(next)) => version = next,
            (Some((status, labels)), None) if status == "retracted" => return Ok(Some((version, labels))),
            _ => return Ok(None),
        }
    }
}

/// Every version of a fact, oldest first, following `supersedes` both ways.
pub async fn history(conn: &mut PgConnection, table: &str, row_id: Uuid) -> Result<Vec<Map<String, Value>>> {
    let t = checked(table)?;
    let sql = format!(
        "with recursive back as (select t.*, 0 as chain_pos from {t} t where id = $1 \
         union all select t.*, b.chain_pos - 1 from {t} t join back b on t.id = b.supersedes), \
         fwd as (select t.*, 0 as chain_pos from {t} t where id = $1 \
         union all select t.*, f.chain_pos + 1 from {t} t join fwd f on t.supersedes = f.id) \
         select * from back union select * from fwd order by chain_pos"
    );
    let rows = sqlx::query(AssertSqlSafe(sql.as_str()))
        .bind(row_id)
        .fetch_all(conn)
        .await?;
    // Chain order, not recorded_at: a correction made in the same transaction has the same now().
    rows.iter()
        .map(|r| {
            let mut m = row_to_json(r)?;
            m.shift_remove("chain_pos");
            Ok(m)
        })
        .collect()
}

/// Which approved versions to read at a cutoff. Provisional facts belong to review.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VersionView {
    #[default]
    Current,
    History,
    All,
}

impl VersionView {
    pub(crate) fn predicate(self, cutoff: &str) -> String {
        let current = visible_sql("", cutoff);
        let recorded =
            format!("status <> 'provisional' and recorded_at <= coalesce(cast({cutoff} as timestamptz), 'infinity')");
        match self {
            Self::Current => current,
            Self::History => format!("{recorded} and not {current}"),
            Self::All => recorded,
        }
    }
}

/// Whether a stored transition is newer than the caller's snapshot.
pub(crate) fn left_after(superseded_at: Option<DateTime<Utc>>, cutoff: Option<DateTime<Utc>>) -> bool {
    superseded_at.zip(cutoff).is_some_and(|(at, cutoff)| at > cutoff)
}

/// SQL predicate: rows visible as of `param` (a timestamptz bind such as `$2`). The current view
/// when the bind is null.
pub fn visible_sql(alias: &str, param: &str) -> String {
    let a = if alias.is_empty() {
        String::new()
    } else {
        format!("{alias}.")
    };
    format!(
        "(case when cast({param} as timestamptz) is null then {a}status = 'current' \
         else {a}recorded_at <= cast({param} as timestamptz) and {a}status <> 'provisional' \
         and ({a}superseded_at is null or {a}superseded_at > cast({param} as timestamptz)) end)"
    )
}
