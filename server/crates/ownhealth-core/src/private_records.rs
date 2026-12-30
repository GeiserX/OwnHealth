//! Versioned care directives and sensitive cycle records (MCP v2 lane C).
//!
//! Care directives capture a person's standing preferences or decisions separately from
//! clinician orders, with full version history and sensitivity gating.
//!
//! Cycle records store a local-date log with validated flow, pain (0..=10), registered
//! symptom IDs (up to 20), and an optional note. Cycle data always requires both
//! `read:records` and `read:sensitive` (on the same permission grant) and is excluded
//! from clinician-facing summaries and links.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::access::Permission;
use crate::error::{Error, Result, is_unique_violation};
use crate::notes::{
    LifecycleFilter, TITLE_MAX_CHARS, redact_hidden_successor_reasons, redact_supersedes, validate_reason,
    validate_sensitivity,
};
use crate::provenance::{SrcRef, ensure_src};

pub const DIRECTIVE_STATUSES: [&str; 2] = ["active", "retired"];
pub const DIRECTIVE_BODY_MAX_CHARS: usize = 4_000;

pub const CYCLE_FLOWS: [&str; 5] = ["none", "spotting", "light", "medium", "heavy"];
pub const CYCLE_PAIN_MIN: i16 = 0;
pub const CYCLE_PAIN_MAX: i16 = 10;
pub const CYCLE_MAX_SYMPTOMS: usize = 20;
pub const CYCLE_NOTE_MAX_CHARS: usize = 4_000;

/// Minimum gap in days between bleeding episodes to consider a new cycle start.
const MIN_NEW_CYCLE_GAP_DAYS: i64 = 14;

/// Registered cycle symptom identifiers.
pub const CYCLE_SYMPTOMS: [&str; 20] = [
    "cramps",
    "headache",
    "migraine",
    "bloating",
    "fatigue",
    "back_pain",
    "pelvic_pain",
    "breast_tenderness",
    "nausea",
    "acne",
    "mood_changes",
    "anxiety",
    "irritability",
    "insomnia",
    "hot_flashes",
    "dizziness",
    "cravings",
    "constipation",
    "diarrhea",
    "discharge_changes",
];

/// Ensure a date can be sent to PostgreSQL as a `date`.
pub fn validate_postgres_date(field: &str, date: NaiveDate) -> Result<()> {
    // PostgreSQL's lower bound is 4713-01-01 BC Julian (-4713-11-24 proleptic Gregorian).
    // PostgreSQL also accepts every date up through chrono's maximum (+262142-12-31).
    const MIN_DATE: NaiveDate = NaiveDate::from_ymd_opt(-4713, 11, 24).expect("valid minimum date");
    if date < MIN_DATE {
        return Err(Error::Invalid(format!(
            "{field} must be within the PostgreSQL date range (4713 BC to 5874897 AD)."
        )));
    }
    Ok(())
}

/// The first and last day a cycle record may name: years 1 to 9999, the dates the cycle CSV writes and
/// reads as `YYYY-MM-DD` (`cycle_csv`). One bound for every cycle writer (a daily entry, a period, an
/// import row), so every stored cycle record survives an export and a re-import unchanged, and the
/// day arithmetic of a period or a history never reaches the end of the calendar.
// A const `match`: an invalid literal stops the build, and nothing can panic at run time.
pub const CYCLE_DATE_MIN: NaiveDate = match NaiveDate::from_ymd_opt(1, 1, 1) {
    Some(date) => date,
    None => panic!("0001-01-01 is a date"),
};
pub const CYCLE_DATE_MAX: NaiveDate = match NaiveDate::from_ymd_opt(9999, 12, 31) {
    Some(date) => date,
    None => panic!("9999-12-31 is a date"),
};

/// Refuse a cycle date outside [`CYCLE_DATE_MIN`]..=[`CYCLE_DATE_MAX`], naming the field.
pub fn validate_cycle_date(field: &str, date: NaiveDate) -> Result<()> {
    if !(CYCLE_DATE_MIN..=CYCLE_DATE_MAX).contains(&date) {
        return Err(Error::Invalid(format!(
            "{field} must be a date from 0001-01-01 to 9999-12-31."
        )));
    }
    Ok(())
}

fn check_no_nul(field: &str, value: &str) -> Result<()> {
    if value.contains('\0') {
        return Err(Error::Invalid(format!("{field} cannot contain NUL characters.")));
    }
    Ok(())
}

fn require_records_read(perm: &Permission) -> Result<()> {
    if !perm.has("read:records") {
        return Err(Error::access_denied(
            "insufficient_scope",
            "read:records scope is required.",
        ));
    }
    Ok(())
}

fn require_sensitive_read(perm: &Permission, what: &str) -> Result<()> {
    if !perm.has("read:records") || !perm.may_read_sensitive("read:records") {
        return Err(Error::access_denied(
            "insufficient_scope",
            format!("read:records and read:sensitive scopes are required for {what}."),
        ));
    }
    perm.record_read(&["read:records", "read:sensitive"]);
    Ok(())
}

fn require_sensitive_write(perm: &Permission, what: &str) -> Result<()> {
    if !perm.own_only().may_read_sensitive("read:records") {
        return Err(Error::access_denied(
            "insufficient_scope",
            format!("read:sensitive scope is required for {what}."),
        ));
    }
    Ok(())
}

// ============================================================ Care directives ====

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectiveIn {
    pub profile_id: Uuid,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub directive_status: Option<String>,
    #[serde(default)]
    pub effective_on: Option<NaiveDate>,
    #[serde(default = "default_author_kind")]
    pub author_kind: String,
    #[serde(default)]
    pub author_id: Option<Uuid>,
    #[serde(default)]
    pub sensitivity: Vec<String>,
}

fn default_author_kind() -> String {
    "person".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct DirectiveRow {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub title: String,
    pub body: String,
    pub directive_status: String,
    pub effective_on: Option<NaiveDate>,
    pub author_kind: String,
    pub author_id: Option<Uuid>,
    pub recorded_at: DateTime<Utc>,
    pub src_id: String,
    pub accepted_by: String,
    pub status: String,
    pub status_reason: Option<String>,
    pub supersedes: Option<Uuid>,
    pub superseded_at: Option<DateTime<Utc>>,
    pub sensitivity: Vec<String>,
}

impl DirectiveRow {
    pub fn is_sensitive(&self) -> bool {
        !self.sensitivity.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
pub struct DirectiveListFilter {
    pub directive_status: Option<String>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub lifecycle: LifecycleFilter,
}

const DIRECTIVE_COLS: &str = "id, profile_id, title, body, directive_status, effective_on, \
                              author_kind, author_id, recorded_at, src_id, accepted_by, \
                              status, status_reason, supersedes, superseded_at, sensitivity";

/// The checks a directive version passes before it is stored.
pub fn validate_directive(input: &DirectiveIn, status: &str) -> Result<(String, String, Vec<String>)> {
    if let Some(date) = input.effective_on {
        validate_postgres_date("effective_on", date)?;
    }
    check_no_nul("title", &input.title)?;
    let title = input.title.trim();
    if title.is_empty() {
        return Err(Error::Invalid("directive title must not be blank.".into()));
    }
    if title.chars().count() > TITLE_MAX_CHARS {
        return Err(Error::Invalid(format!(
            "directive title must be at most {TITLE_MAX_CHARS} characters."
        )));
    }
    check_no_nul("body", &input.body)?;
    if input.body.trim().is_empty() {
        return Err(Error::Invalid("directive body must not be blank.".into()));
    }
    if input.body.chars().count() > DIRECTIVE_BODY_MAX_CHARS {
        return Err(Error::Invalid(format!(
            "directive body must be at most {DIRECTIVE_BODY_MAX_CHARS} characters."
        )));
    }
    if !DIRECTIVE_STATUSES.contains(&status) {
        return Err(Error::Invalid(format!(
            "directive status must be 'active' or 'retired' (got {status:?})"
        )));
    }
    if !matches!(input.author_kind.as_str(), "person" | "agent" | "import") {
        return Err(Error::Invalid(format!(
            "unsupported author_kind: {}",
            input.author_kind
        )));
    }
    let sensitivity = validate_sensitivity(&input.sensitivity)?;
    Ok((title.to_string(), input.body.clone(), sensitivity))
}

pub async fn list_directives(
    conn: &mut PgConnection,
    perm: &Permission,
    filter: &DirectiveListFilter,
) -> Result<Vec<DirectiveRow>> {
    require_records_read(perm)?;
    if let Some(status) = filter.directive_status.as_deref() {
        check_no_nul("status", status)?;
    }
    let include_sensitive = perm.may_read_sensitive("read:records");
    if include_sensitive {
        perm.record_read(&["read:records", "read:sensitive"]);
    } else {
        perm.record_read(&["read:records"]);
    }
    let sql = format!(
        "select {DIRECTIVE_COLS} from care_directive \
         where profile_id = $1 \
           and ($2::bool or cardinality(sensitivity) = 0) \
           and ($3::text is null or directive_status = $3) \
           and status = any($4) \
           and ($5::date is null or coalesce(effective_on, (recorded_at at time zone 'UTC')::date) >= $5) \
           and ($6::date is null or coalesce(effective_on, (recorded_at at time zone 'UTC')::date) <= $6) \
         order by coalesce(effective_on, (recorded_at at time zone 'UTC')::date) desc, recorded_at desc, id desc"
    );
    let mut rows: Vec<DirectiveRow> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(perm.profile.id)
        .bind(include_sensitive)
        .bind(filter.directive_status.as_deref())
        .bind(filter.lifecycle.statuses())
        .bind(filter.from)
        .bind(filter.to)
        .fetch_all(&mut *conn)
        .await?;

    redact_supersedes(
        &mut *conn,
        perm,
        "care_directive",
        rows.iter_mut().map(|row| &mut row.supersedes),
    )
    .await?;
    redact_hidden_successor_reasons(
        &mut *conn,
        perm,
        "care_directive",
        rows.iter_mut()
            .map(|row| (row.id, row.status.as_str(), &mut row.status_reason)),
    )
    .await?;
    Ok(rows)
}

pub async fn get_directive(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<Option<DirectiveRow>> {
    require_records_read(perm)?;
    let include_sensitive = perm.may_read_sensitive("read:records");
    if include_sensitive {
        perm.record_read(&["read:records", "read:sensitive"]);
    } else {
        perm.record_read(&["read:records"]);
    }
    let sql = format!("select {DIRECTIVE_COLS} from care_directive where id = $1 and profile_id = $2");
    let Some(mut row) = sqlx::query_as::<_, DirectiveRow>(AssertSqlSafe(sql.as_str()))
        .bind(id)
        .bind(perm.profile.id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    if row.is_sensitive() && !include_sensitive {
        return Ok(None);
    }
    redact_supersedes(&mut *conn, perm, "care_directive", std::iter::once(&mut row.supersedes)).await?;
    redact_hidden_successor_reasons(
        &mut *conn,
        perm,
        "care_directive",
        std::iter::once((row.id, row.status.as_str(), &mut row.status_reason)),
    )
    .await?;
    Ok(Some(row))
}

pub async fn directive_history(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<Vec<DirectiveRow>> {
    require_records_read(perm)?;
    let include_sensitive = perm.may_read_sensitive("read:records");
    if include_sensitive {
        perm.record_read(&["read:records", "read:sensitive"]);
    } else {
        perm.record_read(&["read:records"]);
    }
    let mut chain = Vec::new();
    let mut current = Some(id);
    let mut seen = HashSet::new();
    let sql = format!("select {DIRECTIVE_COLS} from care_directive where id = $1 and profile_id = $2");
    while let Some(cid) = current {
        if !seen.insert(cid) {
            break;
        }
        let Some(row) = sqlx::query_as::<_, DirectiveRow>(AssertSqlSafe(sql.as_str()))
            .bind(cid)
            .bind(perm.profile.id)
            .fetch_optional(&mut *conn)
            .await?
        else {
            break;
        };
        if cid == id && row.is_sensitive() && !include_sensitive {
            break;
        }
        current = row.supersedes;
        if !row.is_sensitive() || include_sensitive {
            chain.push(row);
        }
    }
    redact_supersedes(
        &mut *conn,
        perm,
        "care_directive",
        chain.iter_mut().map(|row| &mut row.supersedes),
    )
    .await?;
    redact_hidden_successor_reasons(
        &mut *conn,
        perm,
        "care_directive",
        chain
            .iter_mut()
            .map(|row| (row.id, row.status.as_str(), &mut row.status_reason)),
    )
    .await?;
    Ok(chain)
}

pub async fn add_directive(
    conn: &mut PgConnection,
    perm: &Permission,
    input: &DirectiveIn,
    src: &SrcRef,
    accepted_by: &str,
) -> Result<DirectiveRow> {
    if input.profile_id != perm.profile.id {
        return Err(Error::Invalid(
            "directive profile_id does not match target profile.".into(),
        ));
    }
    let status = input.directive_status.as_deref().unwrap_or("active");
    let (title, body, sensitivity) = validate_directive(input, status)?;
    if !sensitivity.is_empty() {
        require_sensitive_write(perm, "sensitive care directives")?;
    }
    let src_id = ensure_src(&mut *conn, src, Some(perm.profile.id)).await?;
    let sql = format!(
        "insert into care_directive (profile_id, title, body, directive_status, effective_on, \
         author_kind, author_id, src_id, accepted_by, sensitivity) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         returning {DIRECTIVE_COLS}"
    );
    let row = sqlx::query_as::<_, DirectiveRow>(AssertSqlSafe(sql.as_str()))
        .bind(perm.profile.id)
        .bind(title)
        .bind(body)
        .bind(status)
        .bind(input.effective_on)
        .bind(&input.author_kind)
        .bind(input.author_id)
        .bind(&src_id)
        .bind(accepted_by)
        .bind(&sensitivity)
        .fetch_one(&mut *conn)
        .await?;
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
pub async fn correct_directive(
    conn: &mut PgConnection,
    perm: &Permission,
    id: Uuid,
    input: &DirectiveIn,
    sensitivity_override: Option<&[String]>,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
) -> Result<DirectiveRow> {
    let reason = validate_reason(reason)?;
    let lock_sql = format!("select {DIRECTIVE_COLS} from care_directive where id = $1 for update");
    let Some(old) = sqlx::query_as::<_, DirectiveRow>(AssertSqlSafe(lock_sql.as_str()))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Err(Error::NotFound("No such care directive.".into()));
    };
    if old.profile_id != perm.profile.id {
        return Err(Error::NotFound("No such care directive.".into()));
    }
    if old.is_sensitive() && !perm.own_only().may_read_sensitive("read:records") {
        return Err(Error::NotFound("No such care directive.".into()));
    }
    if old.status != "current" {
        return Err(Error::Lifecycle(format!(
            "care_directive {id} is {}; only current directives can be corrected.",
            old.status
        )));
    }

    let mut effective = input.clone();
    effective.profile_id = perm.profile.id;
    effective.sensitivity = match sensitivity_override {
        Some(labels) => labels.to_vec(),
        None => old.sensitivity.clone(),
    };
    let status = effective.directive_status.as_deref().unwrap_or(&old.directive_status);
    let (title, body, sensitivity) = validate_directive(&effective, status)?;
    if !sensitivity.is_empty() {
        require_sensitive_write(perm, "sensitive care directives")?;
    }

    let src_id = ensure_src(&mut *conn, src, Some(perm.profile.id)).await?;
    sqlx::query(
        "update care_directive set status = 'superseded', status_reason = $2, superseded_at = clock_timestamp() \
         where id = $1",
    )
    .bind(id)
    .bind(&reason)
    .execute(&mut *conn)
    .await?;
    crate::migrate::refuse_newer_schema(&mut *conn).await?;

    let insert_sql = format!(
        "insert into care_directive (profile_id, title, body, directive_status, effective_on, \
         author_kind, author_id, src_id, accepted_by, supersedes, sensitivity) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         returning {DIRECTIVE_COLS}"
    );
    let row = sqlx::query_as::<_, DirectiveRow>(AssertSqlSafe(insert_sql.as_str()))
        .bind(perm.profile.id)
        .bind(title)
        .bind(body)
        .bind(status)
        .bind(effective.effective_on)
        .bind(&effective.author_kind)
        .bind(effective.author_id)
        .bind(&src_id)
        .bind(accepted_by)
        .bind(id)
        .bind(&sensitivity)
        .fetch_one(&mut *conn)
        .await?;
    Ok(row)
}

pub async fn retract_directive(conn: &mut PgConnection, perm: &Permission, id: Uuid, reason: &str) -> Result<()> {
    let reason = validate_reason(reason)?;
    let lock_sql = format!("select {DIRECTIVE_COLS} from care_directive where id = $1 for update");
    let Some(old) = sqlx::query_as::<_, DirectiveRow>(AssertSqlSafe(lock_sql.as_str()))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Err(Error::NotFound("No such care directive.".into()));
    };
    if old.profile_id != perm.profile.id {
        return Err(Error::NotFound("No such care directive.".into()));
    }
    if old.is_sensitive() && !perm.own_only().may_read_sensitive("read:records") {
        return Err(Error::NotFound("No such care directive.".into()));
    }
    if old.status != "current" {
        return Err(Error::Lifecycle(format!(
            "care_directive {id} is {}; only current directives can be retracted.",
            old.status
        )));
    }
    sqlx::query(
        "update care_directive set status = 'retracted', status_reason = $2, superseded_at = clock_timestamp() \
         where id = $1",
    )
    .bind(id)
    .bind(&reason)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

// =============================================================== Cycle records ====

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CycleEntryIn {
    pub profile_id: Uuid,
    pub date: NaiveDate,
    #[serde(default)]
    pub flow: Option<String>,
    #[serde(default)]
    pub pain: Option<i16>,
    #[serde(default)]
    pub symptoms: Vec<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub sensitivity: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct CycleEntryRow {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub entry_date: NaiveDate,
    pub flow: Option<String>,
    pub pain: Option<i16>,
    pub symptoms: Vec<String>,
    pub note: Option<String>,
    pub recorded_at: DateTime<Utc>,
    pub src_id: String,
    pub accepted_by: String,
    pub status: String,
    pub status_reason: Option<String>,
    pub supersedes: Option<Uuid>,
    pub superseded_at: Option<DateTime<Utc>>,
    pub sensitivity: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CycleListFilter {
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub lifecycle: LifecycleFilter,
}

const CYCLE_COLS: &str = "id, profile_id, entry_date, flow, pain, symptoms, note, \
                          recorded_at, src_id, accepted_by, status, status_reason, \
                          supersedes, superseded_at, sensitivity";

fn validate_cycle_entry(input: &CycleEntryIn) -> Result<(Option<String>, Vec<String>, Vec<String>)> {
    validate_cycle_date("cycle date", input.date)?;
    if let Some(flow) = &input.flow
        && !CYCLE_FLOWS.contains(&flow.as_str())
    {
        return Err(Error::Invalid(format!(
            "flow must be one of {:?} (got {flow:?})",
            CYCLE_FLOWS
        )));
    }
    if let Some(pain) = input.pain
        && !(CYCLE_PAIN_MIN..=CYCLE_PAIN_MAX).contains(&pain)
    {
        return Err(Error::Invalid(format!(
            "pain must be between {CYCLE_PAIN_MIN} and {CYCLE_PAIN_MAX} (got {pain})"
        )));
    }
    let mut seen_sym = HashSet::new();
    let mut symptoms = Vec::with_capacity(input.symptoms.len());
    for s in &input.symptoms {
        if !CYCLE_SYMPTOMS.contains(&s.as_str()) {
            return Err(Error::Invalid(format!("unknown cycle symptom id: {s}")));
        }
        if seen_sym.insert(s.as_str()) {
            symptoms.push(s.clone());
        }
    }
    if symptoms.len() > CYCLE_MAX_SYMPTOMS {
        return Err(Error::Invalid(format!(
            "at most {CYCLE_MAX_SYMPTOMS} symptoms are allowed."
        )));
    }
    let note = match &input.note {
        Some(n) => {
            check_no_nul("note", n)?;
            let trimmed = n.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().count() > CYCLE_NOTE_MAX_CHARS {
                return Err(Error::Invalid(format!(
                    "cycle note must be at most {CYCLE_NOTE_MAX_CHARS} characters."
                )));
            } else {
                Some(trimmed.to_string())
            }
        }
        None => None,
    };

    let mut sensitivity = validate_sensitivity(&input.sensitivity)?;
    if !sensitivity.iter().any(|s| s == "reproductive") {
        sensitivity.push("reproductive".into());
    }
    Ok((note, symptoms, sensitivity))
}

pub async fn list_cycle_entries(
    conn: &mut PgConnection,
    perm: &Permission,
    filter: &CycleListFilter,
) -> Result<Vec<CycleEntryRow>> {
    require_sensitive_read(perm, "cycle records")?;
    let sql = format!(
        "select {CYCLE_COLS} from cycle_entry \
         where profile_id = $1 and status = any($2) \
           and ($3::date is null or entry_date >= $3) \
           and ($4::date is null or entry_date <= $4) \
         order by entry_date desc, id desc"
    );
    let rows: Vec<CycleEntryRow> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(perm.profile.id)
        .bind(filter.lifecycle.statuses())
        .bind(filter.from)
        .bind(filter.to)
        .fetch_all(&mut *conn)
        .await?;

    Ok(rows)
}

pub async fn get_cycle_entry(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<Option<CycleEntryRow>> {
    require_sensitive_read(perm, "cycle records")?;
    let sql = format!("select {CYCLE_COLS} from cycle_entry where id = $1 and profile_id = $2");
    Ok(sqlx::query_as::<_, CycleEntryRow>(AssertSqlSafe(sql.as_str()))
        .bind(id)
        .bind(perm.profile.id)
        .fetch_optional(&mut *conn)
        .await?)
}

pub async fn cycle_entry_history(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<Vec<CycleEntryRow>> {
    require_sensitive_read(perm, "cycle records")?;
    let mut chain = Vec::new();
    let mut current = Some(id);
    let mut seen = HashSet::new();
    let sql = format!("select {CYCLE_COLS} from cycle_entry where id = $1 and profile_id = $2");
    while let Some(cid) = current {
        if !seen.insert(cid) {
            break;
        }
        let Some(row) = sqlx::query_as::<_, CycleEntryRow>(AssertSqlSafe(sql.as_str()))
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

pub async fn add_cycle_entry(
    conn: &mut PgConnection,
    perm: &Permission,
    input: &CycleEntryIn,
    src: &SrcRef,
    accepted_by: &str,
) -> Result<CycleEntryRow> {
    if input.profile_id != perm.profile.id {
        return Err(Error::Invalid(
            "cycle_entry profile_id does not match target profile.".into(),
        ));
    }
    require_sensitive_write(perm, "cycle records")?;
    let (note, symptoms, sensitivity) = validate_cycle_entry(input)?;
    crate::cycle_history::claim_write_xid(&mut *conn, perm.profile.id).await?;

    let existing: Option<Uuid> = sqlx::query_scalar(
        "select id from cycle_entry where profile_id = $1 and entry_date = $2 and status = 'current' for update",
    )
    .bind(perm.profile.id)
    .bind(input.date)
    .fetch_optional(&mut *conn)
    .await?;
    if existing.is_some() {
        return Err(Error::Lifecycle(format!(
            "A current cycle entry already exists for {}; correct it instead.",
            input.date
        )));
    }

    let src_id = ensure_src(&mut *conn, src, Some(perm.profile.id)).await?;
    let sql = format!(
        "insert into cycle_entry (profile_id, entry_date, flow, pain, symptoms, note, \
         src_id, accepted_by, sensitivity, recorded_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, clock_timestamp()) \
         returning {CYCLE_COLS}"
    );
    let row = sqlx::query_as::<_, CycleEntryRow>(AssertSqlSafe(sql.as_str()))
        .bind(perm.profile.id)
        .bind(input.date)
        .bind(&input.flow)
        .bind(input.pain)
        .bind(&symptoms)
        .bind(note)
        .bind(&src_id)
        .bind(accepted_by)
        .bind(&sensitivity)
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| {
            if is_unique_violation(&err, "cycle_entry_one_current_per_day") {
                Error::Lifecycle(format!(
                    "A current cycle entry already exists for {}; correct it instead.",
                    input.date
                ))
            } else {
                Error::Db(err)
            }
        })?;
    Ok(row)
}

/// The moment a replacement is recorded: the moment its predecessor (`$9`) stopped being current,
/// so the two versions change places at one instant and no cutoff sees both as current (a resumed
/// page reads at its first page's cutoff, `ownhealth-mcp` `committed_cutoff`).
const REPLACES_AT: &str = "(select p.superseded_at from cycle_entry p where p.id = $9)";

#[allow(clippy::too_many_arguments)]
pub async fn correct_cycle_entry(
    conn: &mut PgConnection,
    perm: &Permission,
    id: Uuid,
    input: &CycleEntryIn,
    sensitivity_override: Option<&[String]>,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
) -> Result<CycleEntryRow> {
    let reason = validate_reason(reason)?;
    require_sensitive_write(perm, "cycle records")?;
    crate::cycle_history::claim_write_xid(&mut *conn, perm.profile.id).await?;

    let lock_sql = format!("select {CYCLE_COLS} from cycle_entry where id = $1 for update");
    let Some(old) = sqlx::query_as::<_, CycleEntryRow>(AssertSqlSafe(lock_sql.as_str()))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Err(Error::NotFound("No such cycle entry.".into()));
    };
    if old.profile_id != perm.profile.id {
        return Err(Error::NotFound("No such cycle entry.".into()));
    }
    if old.status != "current" {
        return Err(Error::Lifecycle(format!(
            "cycle_entry {id} is {}; only current entries can be corrected.",
            old.status
        )));
    }

    let mut effective = input.clone();
    effective.profile_id = perm.profile.id;
    effective.sensitivity = match sensitivity_override {
        Some(labels) => labels.to_vec(),
        None => old.sensitivity.clone(),
    };
    let (note, symptoms, sensitivity) = validate_cycle_entry(&effective)?;

    if effective.date != old.entry_date {
        let conflict: Option<Uuid> = sqlx::query_scalar(
            "select id from cycle_entry where profile_id = $1 and entry_date = $2 and status = 'current' and id <> $3",
        )
        .bind(perm.profile.id)
        .bind(effective.date)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        if conflict.is_some() {
            return Err(Error::Lifecycle(format!(
                "A current cycle entry already exists for {}.",
                effective.date
            )));
        }
    }

    let src_id = ensure_src(&mut *conn, src, Some(perm.profile.id)).await?;
    sqlx::query(
        "update cycle_entry set status = 'superseded', status_reason = $2, superseded_at = clock_timestamp() \
         where id = $1",
    )
    .bind(id)
    .bind(&reason)
    .execute(&mut *conn)
    .await?;
    crate::migrate::refuse_newer_schema(&mut *conn).await?;

    let insert_sql = format!(
        "insert into cycle_entry (profile_id, entry_date, flow, pain, symptoms, note, \
         src_id, accepted_by, supersedes, sensitivity, recorded_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, {REPLACES_AT}) \
         returning {CYCLE_COLS}"
    );
    let row = sqlx::query_as::<_, CycleEntryRow>(AssertSqlSafe(insert_sql.as_str()))
        .bind(perm.profile.id)
        .bind(effective.date)
        .bind(&effective.flow)
        .bind(effective.pain)
        .bind(&symptoms)
        .bind(note)
        .bind(&src_id)
        .bind(accepted_by)
        .bind(id)
        .bind(&sensitivity)
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| {
            if is_unique_violation(&err, "cycle_entry_one_current_per_day") {
                Error::Lifecycle(format!("A current cycle entry already exists for {}.", effective.date))
            } else {
                Error::Db(err)
            }
        })?;
    Ok(row)
}

pub async fn retract_cycle_entry(conn: &mut PgConnection, perm: &Permission, id: Uuid, reason: &str) -> Result<()> {
    let reason = validate_reason(reason)?;
    require_sensitive_write(perm, "cycle records")?;
    crate::cycle_history::claim_write_xid(&mut *conn, perm.profile.id).await?;

    let lock_sql = format!("select {CYCLE_COLS} from cycle_entry where id = $1 for update");
    let Some(old) = sqlx::query_as::<_, CycleEntryRow>(AssertSqlSafe(lock_sql.as_str()))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Err(Error::NotFound("No such cycle entry.".into()));
    };
    if old.profile_id != perm.profile.id {
        return Err(Error::NotFound("No such cycle entry.".into()));
    }
    if old.status != "current" {
        return Err(Error::Lifecycle(format!(
            "cycle_entry {id} is {}; only current entries can be retracted.",
            old.status
        )));
    }
    sqlx::query(
        "update cycle_entry set status = 'retracted', status_reason = $2, superseded_at = clock_timestamp() \
         where id = $1",
    )
    .bind(id)
    .bind(&reason)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

// =================================================== Derived cycle history ====

/// One derived cycle episode computed from logged current cycle entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivedCycle {
    pub start_date: NaiveDate,
    /// `"confirmed"` when the day before `start_date` was explicitly logged as non-bleeding
    /// (`none` or `spotting`); `"inferred"` when the preceding day has no check-in.
    pub start_kind: String,
    pub uncertain_start: bool,
    pub end_date: Option<NaiveDate>,
    pub length_days: Option<i64>,
    pub bleeding_days: usize,
    pub missing_checkin_days: i64,
    pub entry_ids: Vec<Uuid>,
}

fn is_bleeding_flow(flow: Option<&str>) -> bool {
    matches!(flow, Some("light" | "medium" | "heavy"))
}

/// Derive cycle starts and history from current entries up to `as_of` (inclusive).
///
/// Missing check-ins stay unknown rather than being assumed non-bleeding, so a bleeding day
/// whose previous day was not logged is labeled `start_kind: "inferred"` (`uncertain_start: true`).
pub fn derive_cycles(entries: &[CycleEntryRow], as_of: NaiveDate) -> Vec<DerivedCycle> {
    let by_date: BTreeMap<NaiveDate, &CycleEntryRow> = entries
        .iter()
        .filter(|e| e.status == "current" && e.entry_date <= as_of)
        .map(|e| (e.entry_date, e))
        .collect();

    let mut starts: Vec<(NaiveDate, bool)> = Vec::new();
    let mut last_bleed: Option<NaiveDate> = None;

    for (&day, entry) in &by_date {
        if !is_bleeding_flow(entry.flow.as_deref()) {
            continue;
        }
        let is_new_start = match last_bleed {
            None => true,
            Some(prev) => (day - prev).num_days() >= MIN_NEW_CYCLE_GAP_DAYS,
        };
        if is_new_start {
            let prev_day = day - Duration::days(1);
            let prev_logged_non_bleeding = by_date
                .get(&prev_day)
                .is_some_and(|e| matches!(e.flow.as_deref(), Some("none" | "spotting")));
            let uncertain = !prev_logged_non_bleeding;
            starts.push((day, uncertain));
        }
        last_bleed = Some(day);
    }

    let mut cycles = Vec::with_capacity(starts.len());
    for (idx, &(start_date, uncertain_start)) in starts.iter().enumerate() {
        let next_start = starts.get(idx + 1).map(|(d, _)| *d);
        let end_date = next_start.map(|d| d - Duration::days(1));
        let length_days = next_start.map(|d| (d - start_date).num_days());
        let span_end = end_date.unwrap_or(as_of);
        let span_days = (span_end - start_date).num_days().max(0) + 1;

        let mut bleeding_days = 0usize;
        let mut logged_days = 0i64;
        let mut entry_ids = Vec::new();
        for (&day, entry) in by_date.range(start_date..=span_end) {
            let _ = day;
            logged_days += 1;
            if is_bleeding_flow(entry.flow.as_deref()) {
                bleeding_days += 1;
            }
            entry_ids.push(entry.id);
        }

        cycles.push(DerivedCycle {
            start_date,
            start_kind: if uncertain_start {
                "inferred".into()
            } else {
                "confirmed".into()
            },
            uncertain_start,
            end_date,
            length_days,
            bleeding_days,
            missing_checkin_days: (span_days - logged_days).max(0),
            entry_ids,
        });
    }
    cycles
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(day: &str, flow: Option<&str>) -> CycleEntryRow {
        let d = NaiveDate::parse_from_str(day, "%Y-%m-%d").expect("valid test date");
        CycleEntryRow {
            id: Uuid::new_v4(),
            profile_id: Uuid::new_v4(),
            entry_date: d,
            flow: flow.map(str::to_string),
            pain: None,
            symptoms: Vec::new(),
            note: None,
            recorded_at: Utc::now(),
            src_id: "src_test_1".into(),
            accepted_by: "person".into(),
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            superseded_at: None,
            sensitivity: vec!["reproductive".into()],
        }
    }

    #[test]
    fn derive_cycles_distinguishes_confirmed_and_inferred_starts() {
        let entries = vec![
            // Cycle 1: no check-in on 2026-08-31 -> inferred start
            mk_entry("2026-09-01", Some("medium")),
            mk_entry("2026-09-02", Some("heavy")),
            mk_entry("2026-09-03", Some("light")),
            mk_entry("2026-09-04", Some("spotting")),
            // Cycle 2: explicit "none" on 2026-09-28 -> confirmed start on 2026-09-29
            mk_entry("2026-09-28", Some("none")),
            mk_entry("2026-09-29", Some("light")),
            mk_entry("2026-09-30", Some("medium")),
            // Future entry beyond pinned as_of must be excluded
            mk_entry("2026-10-30", Some("heavy")),
        ];
        let as_of = NaiveDate::from_ymd_opt(2026, 10, 10).expect("valid test date");
        let cycles = derive_cycles(&entries, as_of);
        assert_eq!(cycles.len(), 2);

        assert_eq!(
            cycles[0].start_date,
            NaiveDate::from_ymd_opt(2026, 9, 1).expect("valid test date")
        );
        assert_eq!(cycles[0].start_kind, "inferred");
        assert!(cycles[0].uncertain_start);
        assert_eq!(
            cycles[0].end_date,
            Some(NaiveDate::from_ymd_opt(2026, 9, 28).expect("valid test date"))
        );
        assert_eq!(cycles[0].length_days, Some(28));
        assert_eq!(cycles[0].bleeding_days, 3);
        assert_eq!(cycles[0].missing_checkin_days, 23);

        assert_eq!(
            cycles[1].start_date,
            NaiveDate::from_ymd_opt(2026, 9, 29).expect("valid test date")
        );
        assert_eq!(cycles[1].start_kind, "confirmed");
        assert!(!cycles[1].uncertain_start);
        assert_eq!(cycles[1].end_date, None);
        assert_eq!(cycles[1].length_days, None);
        assert_eq!(cycles[1].bleeding_days, 2);
        assert_eq!(cycles[1].missing_checkin_days, 10);
    }

    #[test]
    fn derive_cycles_ignores_spotting_only_and_retracted_entries() {
        let mut retracted = mk_entry("2026-09-10", Some("heavy"));
        retracted.status = "retracted".into();
        let entries = vec![mk_entry("2026-09-05", Some("spotting")), retracted];
        let as_of = NaiveDate::from_ymd_opt(2026, 9, 20).expect("valid test date");
        assert!(derive_cycles(&entries, as_of).is_empty());
    }
}
