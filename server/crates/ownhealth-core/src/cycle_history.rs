//! Cycle history (design 3 of the data-gap plan): periods known only by their first and last day
//! (`cycle_interval`), the sources that corroborate a cycle record (`cycle_source_link`), and the
//! history view.
//!
//! The daily log stays in `cycle_entry` (`private_records`). A stored period never stands in for a
//! day: no flow, pain or symptom is ever derived from it, and a day inside a period with no daily
//! entry counts as not logged. The history view keeps three series apart: the daily entries, the
//! stored periods, and the cycles derived from each of them.
//!
//! Every read needs `read:records` and `read:sensitive` on the same grant; every write also needs
//! `read:sensitive` on the caller's own grant, as for `cycle_entry`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::access::Permission;
use crate::error::{Error, Result};
use crate::notes::{validate_reason, validate_sensitivity};
use crate::private_records::{CycleEntryRow, CycleListFilter, DerivedCycle, derive_cycles, validate_cycle_date};
use crate::provenance::{SrcRef, ensure_src};

/// How well one end of a stored period is known (the `cycle_interval` checks, `check_mirror.rs`).
pub const INTERVAL_PRECISIONS: [&str; 3] = ["day", "month", "year"];
/// How the dates of a stored period came to be known.
pub const INTERVAL_CLASSIFICATIONS: [&str; 3] = ["recorded", "reported", "inferred"];
/// The longest stored period, in days, so a mistyped year cannot store a period of decades.
pub const INTERVAL_MAX_DAYS: i64 = 400;
/// The longest range one history read covers.
pub const HISTORY_MAX_DAYS: i64 = 3_660;
/// The range a history read covers when the caller names none.
pub const HISTORY_DEFAULT_DAYS: i64 = 365;
/// Two period starts further apart than this are a gap in the data, never a cycle length.
pub const INTERVAL_GAP_DAYS: i64 = 90;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CycleIntervalIn {
    pub profile_id: Uuid,
    pub start_on: NaiveDate,
    #[serde(default)]
    pub end_on: Option<NaiveDate>,
    #[serde(default)]
    pub start_precision: Option<String>,
    #[serde(default)]
    pub end_precision: Option<String>,
    #[serde(default)]
    pub classification: Option<String>,
    #[serde(default)]
    pub sensitivity: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct CycleIntervalRow {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub start_on: NaiveDate,
    pub end_on: Option<NaiveDate>,
    pub start_precision: String,
    pub end_precision: Option<String>,
    pub classification: String,
    pub recorded_at: DateTime<Utc>,
    pub src_id: String,
    pub accepted_by: String,
    pub status: String,
    pub status_reason: Option<String>,
    pub supersedes: Option<Uuid>,
    pub superseded_at: Option<DateTime<Utc>>,
    pub sensitivity: Vec<String>,
}

impl CycleIntervalRow {
    /// The days this period covers for certain: both ends known to the day.
    pub fn exact_days(&self) -> Option<(NaiveDate, NaiveDate)> {
        match (
            self.start_precision.as_str(),
            self.end_on,
            self.end_precision.as_deref(),
        ) {
            ("day", Some(end), Some("day")) => Some((self.start_on, end)),
            _ => None,
        }
    }

    /// The last day this period may reach ([`span_end`]).
    pub fn last_known_day(&self) -> NaiveDate {
        span_end(self.start_on, &self.start_precision, self.end_on)
    }

    /// The same dates, precisions and classification.
    pub fn same_values(&self, other: &ValidInterval) -> bool {
        self.start_on == other.start_on
            && self.end_on == other.end_on
            && self.start_precision == other.start_precision
            && self.end_precision == other.end_precision
            && self.classification == other.classification
    }
}

const INTERVAL_COLS: &str = "id, profile_id, start_on, end_on, start_precision, end_precision, classification, \
                             recorded_at, src_id, accepted_by, status, status_reason, supersedes, \
                             superseded_at, sensitivity";

/// A period after validation, as it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidInterval {
    pub start_on: NaiveDate,
    pub end_on: Option<NaiveDate>,
    pub start_precision: String,
    pub end_precision: Option<String>,
    pub classification: String,
    pub sensitivity: Vec<String>,
}

impl ValidInterval {
    /// The last day this period may reach ([`span_end`]).
    pub fn last_known_day(&self) -> NaiveDate {
        span_end(self.start_on, &self.start_precision, self.end_on)
    }
}

/// The last day a period may reach: its end, or, when the end is not known, the last day of the
/// start's own precision (the start day, its month or its year). So a start known only to September
/// covers all of September. Every overlap check uses this rule: the preview, the writers, and the
/// database, whose `cycle_interval_span` (migration 1520) refuses two current periods of one profile
/// that share a day.
pub fn span_end(start_on: NaiveDate, start_precision: &str, end_on: Option<NaiveDate>) -> NaiveDate {
    if let Some(end) = end_on {
        return end;
    }
    let last = match start_precision {
        "year" => NaiveDate::from_ymd_opt(start_on.year(), 12, 31),
        "month" => Some(last_of_month(start_on)),
        _ => None,
    };
    last.unwrap_or(start_on)
}

/// Whether two periods share a day, by [`span_end`].
pub fn spans_overlap(a: &ValidInterval, b: &ValidInterval) -> bool {
    a.start_on <= b.last_known_day() && b.start_on <= a.last_known_day()
}

fn one_of(field: &str, value: &str, allowed: &[&str]) -> Result<String> {
    if allowed.contains(&value) {
        return Ok(value.to_string());
    }
    Err(Error::Invalid(format!(
        "{field} must be one of {} (got {value:?}).",
        allowed.join(", ")
    )))
}

/// The last day of `date`'s month, found within the month: December needs no following January.
fn last_of_month(date: NaiveDate) -> NaiveDate {
    (28..=31).rev().find_map(|day| date.with_day(day)).unwrap_or(date)
}

fn last_day_of_month(date: NaiveDate) -> bool {
    date == last_of_month(date)
}

/// The checks every writer runs: precisions, the bounds a coarse precision stores, order and span.
pub fn validate_interval(input: &CycleIntervalIn) -> Result<ValidInterval> {
    validate_cycle_date("start_on", input.start_on)?;
    if let Some(end) = input.end_on {
        validate_cycle_date("end_on", end)?;
    }
    let start_precision = one_of(
        "start_precision",
        input.start_precision.as_deref().unwrap_or("day"),
        &INTERVAL_PRECISIONS,
    )?;
    match start_precision.as_str() {
        "month" if input.start_on.day() != 1 => {
            return Err(Error::Invalid(
                "With start_precision 'month', start_on is the first day of its month.".into(),
            ));
        }
        "year" if (input.start_on.month(), input.start_on.day()) != (1, 1) => {
            return Err(Error::Invalid(
                "With start_precision 'year', start_on is 1 January.".into(),
            ));
        }
        _ => {}
    }
    let end_precision = match (input.end_on, input.end_precision.as_deref()) {
        (None, None) => None,
        (None, Some(_)) => {
            return Err(Error::Invalid(
                "end_precision needs end_on; leave both empty when the end is not known.".into(),
            ));
        }
        (Some(end), precision) => {
            let precision = one_of("end_precision", precision.unwrap_or("day"), &INTERVAL_PRECISIONS)?;
            match precision.as_str() {
                "month" if !last_day_of_month(end) => {
                    return Err(Error::Invalid(
                        "With end_precision 'month', end_on is the last day of its month.".into(),
                    ));
                }
                "year" if (end.month(), end.day()) != (12, 31) => {
                    return Err(Error::Invalid(
                        "With end_precision 'year', end_on is 31 December.".into(),
                    ));
                }
                _ => {}
            }
            Some(precision)
        }
    };
    if let Some(end) = input.end_on {
        if end < input.start_on {
            return Err(Error::Invalid(
                "end_on is before start_on; a period ends on or after the day it starts.".into(),
            ));
        }
        if (end - input.start_on).num_days() + 1 > INTERVAL_MAX_DAYS {
            return Err(Error::Invalid(format!(
                "A period lasts at most {INTERVAL_MAX_DAYS} days, and end_on is further from start_on than that."
            )));
        }
    }
    let classification = one_of(
        "classification",
        input.classification.as_deref().unwrap_or("reported"),
        &INTERVAL_CLASSIFICATIONS,
    )?;
    let mut sensitivity = validate_sensitivity(&input.sensitivity)?;
    if !sensitivity.iter().any(|s| s == "reproductive") {
        sensitivity.push("reproductive".into());
    }
    Ok(ValidInterval {
        start_on: input.start_on,
        end_on: input.end_on,
        start_precision,
        end_precision,
        classification,
        sensitivity,
    })
}

fn require_sensitive_read(perm: &Permission) -> Result<()> {
    if !perm.has("read:records") || !perm.may_read_sensitive("read:records") {
        return Err(Error::access_denied(
            "insufficient_scope",
            "read:records and read:sensitive scopes are required for cycle records.",
        ));
    }
    perm.record_read(&["read:records", "read:sensitive"]);
    Ok(())
}

fn require_sensitive_write(perm: &Permission) -> Result<()> {
    if !perm.own_only().may_read_sensitive("read:records") {
        return Err(Error::access_denied(
            "insufficient_scope",
            "read:sensitive scope is required for cycle records.",
        ));
    }
    Ok(())
}

/// The export-key kind of a profile's period lock ([`lock_profile_periods`]).
pub const PERIOD_LOCK_KIND: &str = "cycle_periods";

/// Serialize the period writers of one profile, so two overlapping periods never both land. The lock is
/// the profile's export key of [`PERIOD_LOCK_KIND`] (step 2 of the review lock order, `lock_set.rs`): a
/// path takes it after its profile and before any file or row lock. A change of a document with cycle
/// data takes it in its plan (`review_locks`), before the document row.
pub async fn lock_profile_periods(conn: &mut PgConnection, profile_id: Uuid) -> Result<()> {
    crate::lock_set::lock_exports(conn, profile_id, PERIOD_LOCK_KIND).await
}

/// The current periods of a profile that share a day with `period` ([`span_end`], the rule of the
/// database's own constraint), except `skip`.
pub async fn overlapping_periods(
    conn: &mut PgConnection,
    profile_id: Uuid,
    period: &ValidInterval,
    skip: Option<Uuid>,
) -> Result<Vec<CycleIntervalRow>> {
    let sql = format!(
        "select {INTERVAL_COLS} from cycle_interval \
         where profile_id = $1 and status = 'current' and ($5::uuid is null or id <> $5) \
           and cycle_interval_span(start_on, start_precision, end_on) && cycle_interval_span($2, $3, $4) \
         order by start_on, id"
    );
    Ok(sqlx::query_as(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(period.start_on)
        .bind(&period.start_precision)
        .bind(period.end_on)
        .bind(skip)
        .fetch_all(conn)
        .await?)
}

/// The code a page translates when a period would share a day with a stored one.
pub const OVERLAP_CODE: &str = "period_overlap";

/// The database constraint that refuses two current periods of one profile that share a day.
const OVERLAP_CONSTRAINT: &str = "cycle_interval_no_overlap";

/// Advisory lock classid taken in shared mode with `objid = pg_catalog.hashtext(profile_id::text)`
/// by every cycle writer before it stamps `recorded_at`, `superseded_at`, or `linked_at` with
/// `clock_timestamp()`. `ownhealth-mcp`'s `committed_cutoff` inspects `pg_locks` for this per-profile
/// key so page cutoffs wait only for in-flight cycle writers on the same profile.
pub const CYCLE_WRITE_LOCK_CLASSID: i32 = 0x4f48_4359; // "OHCY"

/// Mark this transaction as an in-flight cycle writer for `profile_id` (per-profile shared advisory
/// lock first, then XID) before stamping `recorded_at`/`superseded_at`/`linked_at` with
/// `clock_timestamp()`, so `committed_cutoff` pins strictly before any in-flight cycle writer on
/// that profile and ignores unrelated transactions and writers on other profiles.
pub(crate) async fn claim_write_xid(conn: &mut PgConnection, profile_id: Uuid) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock_shared($1, pg_catalog.hashtext($2::text))")
        .bind(CYCLE_WRITE_LOCK_CLASSID)
        .bind(profile_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("select pg_current_xact_id()").execute(conn).await?;
    Ok(())
}

/// A generic overlap conflict that reveals no stored period's dates or identity.
pub fn generic_overlap_error() -> Error {
    Error::coded(
        OVERLAP_CODE,
        "This period overlaps a stored period; reload and correct that one instead.",
        serde_json::json!({}),
        true,
    )
}

/// A period that would share a day with `other`: the code and the stored period's bounds, so a page
/// says it in the person's language.
pub fn overlap_error(other: &CycleIntervalRow) -> Error {
    let end = other
        .end_on
        .map_or_else(|| "an unknown end".to_string(), |d| d.to_string());
    Error::coded(
        OVERLAP_CODE,
        format!(
            "This period overlaps the stored period from {} to {end}; correct that one instead.",
            other.start_on
        ),
        serde_json::json!({
            "start_on": other.start_on,
            "end_on": other.end_on,
            "start_precision": other.start_precision,
            "end_precision": other.end_precision,
        }),
        true,
    )
}

pub async fn list_intervals(
    conn: &mut PgConnection,
    perm: &Permission,
    filter: &CycleListFilter,
) -> Result<Vec<CycleIntervalRow>> {
    if let (Some(from), Some(to)) = (filter.from, filter.to)
        && from > to
    {
        return Err(Error::Invalid("from must be on or before to.".into()));
    }
    require_sensitive_read(perm)?;
    let sql = format!(
        "select {INTERVAL_COLS} from cycle_interval \
         where profile_id = $1 and status = any($2) \
           and ($3::date is null or upper(cycle_interval_span(start_on, start_precision, end_on)) > $3) \
           and ($4::date is null or start_on <= $4) \
         order by start_on desc, id desc"
    );
    Ok(sqlx::query_as(AssertSqlSafe(sql))
        .bind(perm.profile.id)
        .bind(filter.lifecycle.statuses())
        .bind(filter.from)
        .bind(filter.to)
        .fetch_all(conn)
        .await?)
}

pub async fn get_interval(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<Option<CycleIntervalRow>> {
    require_sensitive_read(perm)?;
    let sql = format!("select {INTERVAL_COLS} from cycle_interval where id = $1 and profile_id = $2");
    Ok(sqlx::query_as(AssertSqlSafe(sql))
        .bind(id)
        .bind(perm.profile.id)
        .fetch_optional(conn)
        .await?)
}

/// The version chain of one period, newest first.
pub async fn interval_history(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<Vec<CycleIntervalRow>> {
    require_sensitive_read(perm)?;
    let sql = format!("select {INTERVAL_COLS} from cycle_interval where id = $1 and profile_id = $2");
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut current = Some(id);
    while let Some(cid) = current {
        if !seen.insert(cid) {
            break;
        }
        let Some(row) = sqlx::query_as::<_, CycleIntervalRow>(AssertSqlSafe(sql.as_str()))
            .bind(cid)
            .bind(perm.profile.id)
            .fetch_optional(&mut *conn)
            .await?
        else {
            break;
        };
        current = row.supersedes;
        chain.push(row);
    }
    Ok(chain)
}

pub async fn add_interval(
    conn: &mut PgConnection,
    perm: &Permission,
    input: &CycleIntervalIn,
    src: &SrcRef,
    accepted_by: &str,
) -> Result<CycleIntervalRow> {
    if input.profile_id != perm.profile.id {
        return Err(Error::Invalid(
            "cycle_interval profile_id does not match target profile.".into(),
        ));
    }
    require_sensitive_write(perm)?;
    let valid = validate_interval(input)?;
    claim_write_xid(&mut *conn, perm.profile.id).await?;
    lock_profile_periods(&mut *conn, perm.profile.id).await?;
    if let Some(other) = overlapping_periods(&mut *conn, perm.profile.id, &valid, None)
        .await?
        .first()
    {
        return Err(overlap_error(other));
    }
    let src_id = ensure_src(&mut *conn, src, Some(perm.profile.id)).await?;
    insert_interval(conn, perm.profile.id, &valid, &src_id, accepted_by, None).await
}

async fn insert_interval(
    conn: &mut PgConnection,
    profile_id: Uuid,
    valid: &ValidInterval,
    src_id: &str,
    accepted_by: &str,
    supersedes: Option<Uuid>,
) -> Result<CycleIntervalRow> {
    let sql = format!(
        "insert into cycle_interval (profile_id, start_on, end_on, start_precision, end_precision, \
         classification, src_id, accepted_by, supersedes, sensitivity, recorded_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, \
         coalesce((select p.superseded_at from cycle_interval p where p.id = $9), clock_timestamp())) returning {INTERVAL_COLS}"
    );
    sqlx::query_as(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(valid.start_on)
        .bind(valid.end_on)
        .bind(&valid.start_precision)
        .bind(&valid.end_precision)
        .bind(&valid.classification)
        .bind(src_id)
        .bind(accepted_by)
        .bind(supersedes)
        .bind(&valid.sensitivity)
        .fetch_one(conn)
        .await
        .map_err(|e| {
            // a writer that did not take the period lock (another app, plain SQL) committed first
            if crate::error::is_exclusion_violation(&e, OVERLAP_CONSTRAINT) {
                generic_overlap_error()
            } else {
                e.into()
            }
        })
}

/// Lock a period of the caller's profile. The profile is in the statement, so an ID of another
/// profile's period answers "not found" without waiting for that profile's writers.
async fn lock_interval(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<CycleIntervalRow> {
    let sql = format!("select {INTERVAL_COLS} from cycle_interval where id = $1 and profile_id = $2 for update");
    sqlx::query_as::<_, CycleIntervalRow>(AssertSqlSafe(sql))
        .bind(id)
        .bind(perm.profile.id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| Error::NotFound("No such cycle period.".into()))
}

#[allow(clippy::too_many_arguments)]
pub async fn correct_interval(
    conn: &mut PgConnection,
    perm: &Permission,
    id: Uuid,
    input: &CycleIntervalIn,
    sensitivity_override: Option<&[String]>,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
) -> Result<CycleIntervalRow> {
    let reason = validate_reason(reason)?;
    require_sensitive_write(perm)?;
    claim_write_xid(&mut *conn, perm.profile.id).await?;
    lock_profile_periods(&mut *conn, perm.profile.id).await?;
    let old = lock_interval(&mut *conn, perm, id).await?;
    if old.status != "current" {
        return Err(Error::Lifecycle(format!(
            "cycle_interval {id} is {}; only current periods can be corrected.",
            old.status
        )));
    }
    let mut effective = input.clone();
    effective.profile_id = perm.profile.id;
    effective.sensitivity = match sensitivity_override {
        Some(labels) => labels.to_vec(),
        None => old.sensitivity.clone(),
    };
    let valid = validate_interval(&effective)?;
    if let Some(other) = overlapping_periods(&mut *conn, perm.profile.id, &valid, Some(id))
        .await?
        .first()
    {
        return Err(overlap_error(other));
    }
    let src_id = ensure_src(&mut *conn, src, Some(perm.profile.id)).await?;
    sqlx::query(
        "update cycle_interval set status = 'superseded', status_reason = $2, superseded_at = clock_timestamp() \
         where id = $1",
    )
    .bind(id)
    .bind(&reason)
    .execute(&mut *conn)
    .await?;
    crate::migrate::refuse_newer_schema(&mut *conn).await?;
    insert_interval(conn, perm.profile.id, &valid, &src_id, accepted_by, Some(id)).await
}

pub async fn retract_interval(conn: &mut PgConnection, perm: &Permission, id: Uuid, reason: &str) -> Result<()> {
    let reason = validate_reason(reason)?;
    require_sensitive_write(perm)?;
    claim_write_xid(&mut *conn, perm.profile.id).await?;
    lock_profile_periods(&mut *conn, perm.profile.id).await?;
    let old = lock_interval(&mut *conn, perm, id).await?;
    if old.status != "current" {
        return Err(Error::Lifecycle(format!(
            "cycle_interval {id} is {}; only current periods can be retracted.",
            old.status
        )));
    }
    sqlx::query(
        "update cycle_interval set status = 'retracted', status_reason = $2, superseded_at = clock_timestamp() \
         where id = $1",
    )
    .bind(id)
    .bind(&reason)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

// ============================================================ Source links ====

/// One cycle record a corroborating source can attach to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CycleRecord {
    Entry(Uuid),
    Interval(Uuid),
}

/// Link a source that says the same as a stored record. Linking the same source twice is a no-op.
pub async fn link_source(
    conn: &mut PgConnection,
    perm: &Permission,
    record: CycleRecord,
    src: &SrcRef,
) -> Result<String> {
    require_sensitive_write(perm)?;
    claim_write_xid(&mut *conn, perm.profile.id).await?;
    let (entry, interval) = match record {
        CycleRecord::Entry(id) => (Some(id), None),
        CycleRecord::Interval(id) => (None, Some(id)),
    };
    let status = lock_record(&mut *conn, perm.profile.id, record).await?;
    match status.as_deref() {
        None => return Err(Error::NotFound("No such cycle record.".into())),
        Some("current") => {}
        Some(other) => {
            return Err(Error::Lifecycle(format!(
                "This cycle record is {other}; a source links only to a current record."
            )));
        }
    }
    let src_id = ensure_src(&mut *conn, src, Some(perm.profile.id)).await?;
    sqlx::query(
        "insert into cycle_source_link (profile_id, entry_id, interval_id, src_id, linked_at) \
         values ($1, $2, $3, $4, clock_timestamp()) \
         on conflict do nothing",
    )
    .bind(perm.profile.id)
    .bind(entry)
    .bind(interval)
    .bind(&src_id)
    .execute(conn)
    .await?;
    Ok(src_id)
}

/// Lock a cycle record of this profile until the transaction ends and read its lifecycle; None when
/// the profile has no such record. A writer that relies on a version it read earlier (the CSV
/// import's plan) calls this before it writes, so a correction cannot slip in between.
pub async fn lock_record(conn: &mut PgConnection, profile_id: Uuid, record: CycleRecord) -> Result<Option<String>> {
    let (sql, id) = match record {
        CycleRecord::Entry(id) => (
            "select status from cycle_entry where id = $1 and profile_id = $2 for update",
            id,
        ),
        CycleRecord::Interval(id) => (
            "select status from cycle_interval where id = $1 and profile_id = $2 for update",
            id,
        ),
    };
    Ok(sqlx::query_scalar(sql)
        .bind(id)
        .bind(profile_id)
        .fetch_optional(conn)
        .await?)
}

/// A link of `cycle_source_link` (the alias `l`) that still corroborates: its source is no file, or
/// the file is still active and still on the link's profile. A retracted file takes its links with it.
pub fn live_link_sql(l: &str) -> String {
    format!(
        "not exists (select 1 from src ls join document ld on ld.id = ls.document_id \
         where ls.id = {l}.src_id and (ld.status <> 'active' or ld.profile_id is distinct from {l}.profile_id))"
    )
}

/// The corroborating sources of these records, oldest link first.
#[derive(Debug, Clone, Default)]
pub struct Corroboration {
    pub entries: HashMap<Uuid, Vec<String>>,
    pub intervals: HashMap<Uuid, Vec<String>>,
}

pub async fn corroborating_sources(
    conn: &mut PgConnection,
    profile_id: Uuid,
    entries: &[Uuid],
    intervals: &[Uuid],
) -> Result<Corroboration> {
    let mut out = Corroboration::default();
    if entries.is_empty() && intervals.is_empty() {
        return Ok(out);
    }
    let rows: Vec<(Option<Uuid>, Option<Uuid>, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "select l.entry_id, l.interval_id, l.src_id from cycle_source_link l \
         where l.profile_id = $1 and (l.entry_id = any($2) or l.interval_id = any($3)) and {} \
         order by l.linked_at, l.id",
        live_link_sql("l")
    )))
    .bind(profile_id)
    .bind(entries)
    .bind(intervals)
    .fetch_all(conn)
    .await?;
    for (entry, interval, src) in rows {
        if let Some(id) = entry {
            out.entries.entry(id).or_default().push(src);
        } else if let Some(id) = interval {
            out.intervals.entry(id).or_default().push(src);
        }
    }
    Ok(out)
}

/// Primary and live corroborating source IDs for a batch of cycle entries and/or intervals on one
/// profile, plus the deduplicated list of all source IDs to pass through the caller's source gate.
#[derive(Debug, Default)]
pub struct CycleRecordSources {
    pub entry_primary: HashMap<Uuid, String>,
    pub interval_primary: HashMap<Uuid, String>,
    pub links: Corroboration,
    pub all_sources: Vec<String>,
}

/// Shared cycle read visibility rule: a cycle record is visible iff its primary source and every
/// live corroborating source link are absent from `hidden`.
pub fn record_sources_visible<V, S: std::hash::BuildHasher>(
    primary_src: &str,
    links: Option<&[String]>,
    hidden: &HashMap<String, V, S>,
) -> bool {
    !hidden.contains_key(primary_src) && links.is_none_or(|srcs| srcs.iter().all(|s| !hidden.contains_key(s)))
}

impl CycleRecordSources {
    /// Load primary `src_id`s and live `cycle_source_link` rows for `entry_ids` and `interval_ids`
    /// on `profile_id`, and collect the deduplicated source IDs to gate.
    pub async fn load(
        conn: &mut PgConnection,
        profile_id: Uuid,
        entry_ids: &[Uuid],
        interval_ids: &[Uuid],
    ) -> Result<Self> {
        let mut out = Self::default();
        if entry_ids.is_empty() && interval_ids.is_empty() {
            return Ok(out);
        }
        if !entry_ids.is_empty() {
            let rows: Vec<(Uuid, String)> =
                sqlx::query_as("select id, src_id from cycle_entry where profile_id = $1 and id = any($2)")
                    .bind(profile_id)
                    .bind(entry_ids)
                    .fetch_all(&mut *conn)
                    .await?;
            out.entry_primary = rows.into_iter().collect();
        }
        if !interval_ids.is_empty() {
            let rows: Vec<(Uuid, String)> =
                sqlx::query_as("select id, src_id from cycle_interval where profile_id = $1 and id = any($2)")
                    .bind(profile_id)
                    .bind(interval_ids)
                    .fetch_all(&mut *conn)
                    .await?;
            out.interval_primary = rows.into_iter().collect();
        }
        out.links = corroborating_sources(&mut *conn, profile_id, entry_ids, interval_ids).await?;
        let mut srcs: Vec<String> = out
            .entry_primary
            .values()
            .chain(out.interval_primary.values())
            .chain(out.links.entries.values().flatten())
            .chain(out.links.intervals.values().flatten())
            .cloned()
            .collect();
        srcs.sort_unstable();
        srcs.dedup();
        out.all_sources = srcs;
        Ok(out)
    }

    pub fn is_entry_visible<V, S: std::hash::BuildHasher>(&self, id: Uuid, hidden: &HashMap<String, V, S>) -> bool {
        let Some(src) = self.entry_primary.get(&id) else {
            return false;
        };
        record_sources_visible(src, self.links.entries.get(&id).map(Vec::as_slice), hidden)
    }

    pub fn is_interval_visible<V, S: std::hash::BuildHasher>(&self, id: Uuid, hidden: &HashMap<String, V, S>) -> bool {
        let Some(src) = self.interval_primary.get(&id) else {
            return false;
        };
        record_sources_visible(src, self.links.intervals.get(&id).map(Vec::as_slice), hidden)
    }
}

// ============================================================ History view ====

/// The cycle between two consecutive stored period starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PeriodCycle {
    pub start_on: NaiveDate,
    pub next_start_on: NaiveDate,
    pub length_days: i64,
    /// Either start is known only to the month or year.
    pub uncertain: bool,
    /// The starts are more than [`INTERVAL_GAP_DAYS`] apart: periods are probably missing from the
    /// data, so this is a gap rather than a cycle length.
    pub gap: bool,
    pub interval_ids: [Uuid; 2],
}

/// Cycles between consecutive current periods, oldest first.
pub fn derive_period_cycles(intervals: &[CycleIntervalRow]) -> Vec<PeriodCycle> {
    let mut current: Vec<&CycleIntervalRow> = intervals.iter().filter(|i| i.status == "current").collect();
    current.sort_by_key(|i| (i.start_on, i.id));
    current
        .windows(2)
        .map(|pair| {
            let (a, b) = (pair[0], pair[1]);
            let length_days = (b.start_on - a.start_on).num_days();
            PeriodCycle {
                start_on: a.start_on,
                next_start_on: b.start_on,
                length_days,
                uncertain: a.start_precision != "day" || b.start_precision != "day",
                gap: length_days > INTERVAL_GAP_DAYS,
                interval_ids: [a.id, b.id],
            }
        })
        .collect()
}

/// How the days of a range are known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct DayCoverage {
    pub days: i64,
    /// Days with a daily entry.
    pub logged: i64,
    /// Days with no daily entry that fall inside a stored period known to the day.
    pub in_period_only: i64,
    /// Every other day: nothing says how it went.
    pub unknown: i64,
}

pub fn day_coverage(
    from: NaiveDate,
    to: NaiveDate,
    entries: &[CycleEntryRow],
    intervals: &[CycleIntervalRow],
) -> DayCoverage {
    if to < from {
        return DayCoverage::default();
    }
    let logged: BTreeSet<NaiveDate> = entries
        .iter()
        .filter(|e| e.status == "current" && e.entry_date >= from && e.entry_date <= to)
        .map(|e| e.entry_date)
        .collect();
    let mut in_period = BTreeSet::new();
    for interval in intervals.iter().filter(|i| i.status == "current") {
        let Some((start, end)) = interval.exact_days() else {
            continue;
        };
        // Count the day, then step: at the calendar's last day there is no next one, so stop there.
        // (`iter_days` would drop that day: it needs the next day before it yields the current one.)
        let last = end.min(to);
        let mut day = start.max(from);
        while day <= last {
            if !logged.contains(&day) {
                in_period.insert(day);
            }
            match day.succ_opt() {
                Some(next) => day = next,
                None => break,
            }
        }
    }
    let days = (to - from).num_days() + 1;
    let logged = logged.len() as i64;
    let in_period_only = in_period.len() as i64;
    DayCoverage {
        days,
        logged,
        in_period_only,
        unknown: days - logged - in_period_only,
    }
}

/// The history of one profile over a range: what was logged each day, the stored periods, and the
/// cycles derived from each, kept apart.
#[derive(Debug, Clone, Serialize)]
pub struct CycleHistory {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub as_of: NaiveDate,
    /// Current daily entries in the range, newest first.
    pub entries: Vec<CycleEntryRow>,
    /// Current periods that share a day with the range, newest first.
    pub intervals: Vec<CycleIntervalRow>,
    /// Cycles derived from the daily entries (`private_records::derive_cycles`) that reach the range.
    pub logged_cycles: Vec<DerivedCycle>,
    /// Cycles between stored period starts that reach the range.
    pub period_cycles: Vec<PeriodCycle>,
    /// Over the range up to `as_of`.
    pub coverage: DayCoverage,
    pub corroboration: CorroborationOut,
}

/// The corroborating sources of the rows in a history, by row id.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CorroborationOut {
    pub entries: BTreeMap<Uuid, Vec<String>>,
    pub intervals: BTreeMap<Uuid, Vec<String>>,
}

/// Resolve a requested range: `to` defaults to `as_of`, `from` to a year before `to`, never before
/// the first day a cycle record may name. Every date of the request (`from`, `to` and `as_of`, each
/// whether or not another is given) is checked against the cycle calendar first, so no date outside
/// it reaches the answer or any day arithmetic. Every history path (REST and MCP) resolves its dates
/// here.
pub fn history_range(
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    as_of: NaiveDate,
) -> Result<(NaiveDate, NaiveDate)> {
    for (field, day) in [("from", from), ("to", to), ("as_of", Some(as_of))] {
        if let Some(day) = day {
            crate::private_records::validate_cycle_date(field, day)?;
        }
    }
    let to = to.unwrap_or(as_of);
    let from = from
        .unwrap_or_else(|| (to - Duration::days(HISTORY_DEFAULT_DAYS - 1)).max(crate::private_records::CYCLE_DATE_MIN));
    if from > to {
        return Err(Error::Invalid("from must be on or before to.".into()));
    }
    if (to - from).num_days() + 1 > HISTORY_MAX_DAYS {
        return Err(Error::Invalid(format!(
            "A history covers at most {HISTORY_MAX_DAYS} days; narrow from and to."
        )));
    }
    Ok((from, to))
}

/// Whether a cycle between period starts reaches the window `from..=to`. Its last day is the day
/// before the next period starts: a cycle whose next period starts on `from` ended before it.
pub fn period_cycle_reaches(start_on: NaiveDate, next_start_on: NaiveDate, from: NaiveDate, to: NaiveDate) -> bool {
    start_on <= to && next_start_on > from
}

/// Build a [`CycleHistory`] from already-authorized current entries, current periods, and their
/// corroborating links. Periods starting after `as_of` are excluded before deriving `period_cycles`
/// and before collecting `intervals`, matching how `derive_cycles` caps daily entries at `as_of`.
pub fn build_cycle_history(
    from: NaiveDate,
    to: NaiveDate,
    as_of: NaiveDate,
    all_entries: Vec<CycleEntryRow>,
    all_intervals: Vec<CycleIntervalRow>,
    links: Corroboration,
) -> CycleHistory {
    let visible_until = to.min(as_of);
    let reaches = |start: NaiveDate, end: Option<NaiveDate>| start <= to && end.unwrap_or(as_of) >= from;
    let logged_cycles = derive_cycles(&all_entries, as_of)
        .into_iter()
        .filter(|c| reaches(c.start_date, c.end_date))
        .collect();
    let intervals_as_of: Vec<CycleIntervalRow> = all_intervals.into_iter().filter(|i| i.start_on <= as_of).collect();
    let period_cycles = derive_period_cycles(&intervals_as_of)
        .into_iter()
        .filter(|c| period_cycle_reaches(c.start_on, c.next_start_on, from, to))
        .collect();
    let entries: Vec<CycleEntryRow> = all_entries
        .into_iter()
        .filter(|e| e.entry_date >= from && e.entry_date <= visible_until)
        .collect();
    let intervals: Vec<CycleIntervalRow> = intervals_as_of
        .into_iter()
        .filter(|i| i.start_on <= to && i.last_known_day() >= from)
        .collect();
    let coverage = day_coverage(from, visible_until, &entries, &intervals);
    let entry_ids: HashSet<Uuid> = entries.iter().map(|e| e.id).collect();
    let interval_ids: HashSet<Uuid> = intervals.iter().map(|i| i.id).collect();
    CycleHistory {
        from,
        to,
        as_of,
        entries,
        intervals,
        logged_cycles,
        period_cycles,
        coverage,
        corroboration: CorroborationOut {
            entries: links
                .entries
                .into_iter()
                .filter(|(id, _)| entry_ids.contains(id))
                .collect(),
            intervals: links
                .intervals
                .into_iter()
                .filter(|(id, _)| interval_ids.contains(id))
                .collect(),
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn a_cycle_ends_the_day_before_the_next_period_starts() {
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        // the next period starts on the window's first day: the cycle ended the day before
        assert!(!period_cycle_reaches(
            d("2026-08-01"),
            d("2026-09-01"),
            d("2026-09-01"),
            d("2026-09-30")
        ));
        // its last day is in the window
        assert!(period_cycle_reaches(
            d("2026-08-01"),
            d("2026-09-02"),
            d("2026-09-01"),
            d("2026-09-30")
        ));
        // it starts on the window's last day
        assert!(period_cycle_reaches(
            d("2026-09-30"),
            d("2026-10-28"),
            d("2026-09-01"),
            d("2026-09-30")
        ));
        assert!(!period_cycle_reaches(
            d("2026-10-01"),
            d("2026-10-28"),
            d("2026-09-01"),
            d("2026-09-30")
        ));
    }

    #[test]
    fn an_as_of_day_outside_the_cycle_calendar_is_refused_not_subtracted_from() {
        for as_of in [
            NaiveDate::MAX,
            NaiveDate::MIN,
            NaiveDate::from_ymd_opt(10_000, 1, 1).unwrap(),
        ] {
            let err = history_range(None, None, as_of).expect_err("refused");
            assert!(err.to_string().contains("as_of"), "{err}");
        }
        // control: the first day of the calendar is a day like any other
        assert_eq!(
            history_range(None, None, crate::private_records::CYCLE_DATE_MIN).unwrap(),
            (
                crate::private_records::CYCLE_DATE_MIN,
                crate::private_records::CYCLE_DATE_MIN
            )
        );
    }

    #[test]
    fn an_as_of_day_outside_the_cycle_calendar_is_refused_when_to_is_given_too() {
        let year_zero = NaiveDate::from_ymd_opt(0, 12, 31).unwrap();
        let after = NaiveDate::from_ymd_opt(10_000, 1, 1).unwrap();
        for as_of in [year_zero, after, NaiveDate::MIN, NaiveDate::MAX] {
            for (from, to) in [
                (Some(d("2026-01-01")), Some(d("2026-12-31"))),
                (None, Some(d("2026-12-31"))),
            ] {
                let err = history_range(from, to, as_of).expect_err("refused");
                assert!(err.to_string().contains("as_of"), "{as_of}: {err}");
            }
        }
        // control: a valid historical as_of stays accepted with an explicit range
        assert_eq!(
            history_range(Some(d("2026-01-01")), Some(d("2026-12-31")), d("0001-01-01")).unwrap(),
            (d("2026-01-01"), d("2026-12-31"))
        );
    }

    #[test]
    fn the_default_history_start_stays_in_the_cycle_calendar() {
        let as_of = d("2026-12-13");
        // an ordinary request keeps its year
        assert_eq!(
            history_range(None, Some(d("2026-12-31")), as_of).unwrap(),
            (d("2026-01-01"), d("2026-12-31"))
        );
        // the earliest day gets a one-day window, never a start in year zero
        assert_eq!(
            history_range(None, Some(d("0001-01-01")), as_of).unwrap(),
            (d("0001-01-01"), d("0001-01-01"))
        );
        let before = NaiveDate::from_ymd_opt(0, 12, 31).unwrap();
        assert!(history_range(Some(before), Some(d("0001-01-01")), as_of).is_err());
        let after = NaiveDate::from_ymd_opt(10_000, 1, 1).unwrap();
        assert!(history_range(Some(d("9999-12-31")), Some(after), as_of).is_err());
    }

    fn input(start: &str, end: Option<&str>) -> CycleIntervalIn {
        CycleIntervalIn {
            profile_id: Uuid::nil(),
            start_on: d(start),
            end_on: end.map(d),
            start_precision: None,
            end_precision: None,
            classification: None,
            sensitivity: Vec::new(),
        }
    }

    fn row(start: &str, end: Option<&str>, precision: &str) -> CycleIntervalRow {
        CycleIntervalRow {
            id: Uuid::new_v4(),
            profile_id: Uuid::nil(),
            start_on: d(start),
            end_on: end.map(d),
            start_precision: precision.into(),
            end_precision: end.map(|_| precision.to_string()),
            classification: "reported".into(),
            recorded_at: Utc::now(),
            src_id: "src_test".into(),
            accepted_by: "person".into(),
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            superseded_at: None,
            sensitivity: vec!["reproductive".into()],
        }
    }

    #[test]
    fn cycle_dates_stay_within_years_1_to_9999() {
        // The last representable month: the span and the month-end check stay inside it, no panic.
        assert_eq!(span_end(d("+262142-12-01"), "month", None), NaiveDate::MAX);
        assert!(last_day_of_month(NaiveDate::MAX));
        assert!(!last_day_of_month(d("+262142-12-30")));
        let last = row("+262142-12-31", Some("+262142-12-31"), "day");
        let c = day_coverage(NaiveDate::MAX, NaiveDate::MAX, &[], std::slice::from_ref(&last));
        assert_eq!((c.days, c.in_period_only), (1, 1));
        // A writer stores only what the CSV can carry back: four-digit years from 1.
        let mut december = input("9999-12-01", Some("9999-12-31"));
        december.start_precision = Some("month".into());
        december.end_precision = Some("month".into());
        assert!(validate_interval(&december).is_ok());
        for (start, end) in [
            ("+10000-01-01", None),
            ("9999-12-31", Some("+10000-01-02")),
            ("0000-12-31", None),
            ("+262142-12-01", Some("+262142-12-31")),
        ] {
            let err = validate_interval(&input(start, end)).unwrap_err().to_string();
            assert!(err.contains("0001-01-01 to 9999-12-31"), "{start}: {err}");
        }
    }

    #[test]
    fn a_period_defaults_to_day_precision_reported_and_reproductive() {
        let valid = validate_interval(&input("2024-03-02", Some("2024-03-06"))).unwrap();
        assert_eq!(valid.start_precision, "day");
        assert_eq!(valid.end_precision.as_deref(), Some("day"));
        assert_eq!(valid.classification, "reported");
        assert_eq!(valid.sensitivity, vec!["reproductive".to_string()]);
    }

    #[test]
    fn coarse_precisions_store_the_widest_bounds() {
        let mut month = input("2024-03-01", Some("2024-03-31"));
        month.start_precision = Some("month".into());
        month.end_precision = Some("month".into());
        assert!(validate_interval(&month).is_ok());
        month.start_on = d("2024-03-05");
        let err = validate_interval(&month).unwrap_err().to_string();
        assert!(err.contains("first day of its month"), "{err}");
        month.start_on = d("2024-03-01");
        month.end_on = Some(d("2024-03-30"));
        assert!(validate_interval(&month).is_err());
        let mut year = input("2019-01-01", Some("2019-12-31"));
        year.start_precision = Some("year".into());
        year.end_precision = Some("year".into());
        assert!(validate_interval(&year).is_ok());
    }

    #[test]
    fn an_unknown_end_has_no_precision_and_order_and_span_are_checked() {
        let open = validate_interval(&input("2024-03-02", None)).unwrap();
        assert_eq!(open.end_precision, None);
        let mut bad = input("2024-03-02", None);
        bad.end_precision = Some("day".into());
        assert!(
            validate_interval(&bad)
                .unwrap_err()
                .to_string()
                .contains("end_precision needs end_on")
        );
        assert!(validate_interval(&input("2024-03-02", Some("2024-03-01"))).is_err());
        assert!(validate_interval(&input("2024-03-02", Some("2026-03-01"))).is_err());
        let mut odd = input("2024-03-02", None);
        odd.classification = Some("guessed".into());
        let err = validate_interval(&odd).unwrap_err().to_string();
        assert!(err.contains("recorded, reported, inferred"), "{err}");
    }

    #[test]
    fn period_cycles_mark_uncertain_starts_and_gaps() {
        let a = row("2024-01-03", Some("2024-01-07"), "day");
        let b = row("2024-01-31", Some("2024-02-04"), "day");
        let c = row("2024-06-01", Some("2024-06-30"), "month");
        let mut gone = row("2024-01-15", Some("2024-01-16"), "day");
        gone.status = "retracted".into();
        let cycles = derive_period_cycles(&[c.clone(), gone, b.clone(), a.clone()]);
        assert_eq!(cycles.len(), 2);
        assert_eq!(cycles[0].length_days, 28);
        assert!(!cycles[0].uncertain && !cycles[0].gap);
        assert_eq!(cycles[0].interval_ids, [a.id, b.id]);
        assert!(cycles[1].uncertain && cycles[1].gap);
    }

    #[test]
    fn coverage_never_counts_a_coarse_period_as_known_days() {
        let mut entry = crate::private_records::CycleEntryRow {
            id: Uuid::new_v4(),
            profile_id: Uuid::nil(),
            entry_date: d("2024-01-04"),
            flow: Some("heavy".into()),
            pain: None,
            symptoms: Vec::new(),
            note: None,
            recorded_at: Utc::now(),
            src_id: "src_test".into(),
            accepted_by: "person".into(),
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            superseded_at: None,
            sensitivity: vec!["reproductive".into()],
        };
        let exact = row("2024-01-03", Some("2024-01-07"), "day");
        let coarse = row("2024-02-01", Some("2024-02-29"), "month");
        let open = row("2024-01-20", None, "day");
        let cov = day_coverage(
            d("2024-01-01"),
            d("2024-02-29"),
            std::slice::from_ref(&entry),
            &[exact, coarse, open],
        );
        assert_eq!(cov.days, 60);
        assert_eq!(cov.logged, 1);
        assert_eq!(cov.in_period_only, 4);
        assert_eq!(cov.unknown, 55);
        entry.status = "superseded".into();
        assert_eq!(day_coverage(d("2024-01-01"), d("2024-01-31"), &[entry], &[]).logged, 0);
    }

    #[test]
    fn a_history_range_defaults_to_a_year_and_is_bounded() {
        let as_of = d("2026-12-10");
        assert_eq!(
            history_range(None, None, as_of).unwrap(),
            (d("2025-12-11"), d("2026-12-10"))
        );
        assert!(history_range(Some(d("2026-12-11")), None, as_of).is_err());
        assert!(history_range(Some(d("2010-01-01")), None, as_of).is_err());
    }

    #[test]
    fn an_unknown_end_reaches_the_end_of_the_starts_precision() {
        assert_eq!(span_end(d("2026-09-01"), "month", None), d("2026-09-30"));
        assert_eq!(span_end(d("2024-02-01"), "month", None), d("2024-02-29"));
        assert_eq!(span_end(d("2026-12-01"), "month", None), d("2026-12-31"));
        assert_eq!(span_end(d("2019-01-01"), "year", None), d("2019-12-31"));
        assert_eq!(span_end(d("2026-09-18"), "day", None), d("2026-09-18"));
        assert_eq!(
            span_end(d("2026-09-01"), "month", Some(d("2026-09-03"))),
            d("2026-09-03")
        );
    }
}
