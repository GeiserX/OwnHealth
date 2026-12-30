//! Versioned appointments and supplement plans (MCP v2 lane J).
//!
//! Both tables follow the clinical lifecycle (`current -> superseded | retracted`), enforced by
//! `oh_clinical_lifecycle_guard()`. An appointment may link a completed visit (`encounter`); a
//! supplement plan records a person's intent and may link an actual course (`medication_statement`)
//! without modifying the clinical medication list or drug check.
//!
//! AI writes to supplement plans always require review (`SUPPLEMENT_PLAN_ALWAYS_REQUIRES_REVIEW`).

use std::collections::HashSet;

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::{AssertSqlSafe, Connection, PgConnection, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::lifecycle::{self, VersionView};
use crate::observations::{ACCEPTED_BY, Committed, SENSITIVITY};
use crate::provenance::{SrcRef, ensure_src};
use crate::pyjson;

pub const APPOINTMENT_TABLE: &str = "appointment";
pub const SUPPLEMENT_PLAN_TABLE: &str = "supplement_plan";

pub const APPOINTMENT_STATUSES: [&str; 3] = ["planned", "completed", "cancelled"];
pub const SUPPLEMENT_DECISIONS: [&str; 5] = ["planned", "taking", "paused", "stopped", "declined"];

pub const MAX_TEXT_LEN: usize = 500;
pub const MAX_PREP_LEN: usize = 4_000;

/// Owner decision in `docs/design/mcp-v2.md`: supplement plans always go to review for AI writes.
pub const SUPPLEMENT_PLAN_ALWAYS_REQUIRES_REVIEW: bool = true;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarePlanKind {
    Appointment,
    SupplementPlan,
}

impl CarePlanKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Appointment => "appointment",
            Self::SupplementPlan => "supplement_plan",
        }
    }

    pub fn table(self) -> &'static str {
        match self {
            Self::Appointment => APPOINTMENT_TABLE,
            Self::SupplementPlan => SUPPLEMENT_PLAN_TABLE,
        }
    }

    /// Whether AI writes for this kind always require human review.
    pub fn always_requires_review(self) -> bool {
        match self {
            Self::Appointment => true,
            Self::SupplementPlan => SUPPLEMENT_PLAN_ALWAYS_REQUIRES_REVIEW,
        }
    }
}

fn default_planned() -> String {
    "planned".into()
}

fn clean_opt_text(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned)
}

fn check_len(field: &str, value: &str, max: usize) -> Result<()> {
    if value.chars().count() > max {
        return Err(Error::Invalid(format!("{field}: must be at most {max} characters")));
    }
    Ok(())
}

fn check_allowed(field: &str, value: &str, allowed: &[&str]) -> Result<()> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "{field}: unknown value {value:?} (want one of {})",
            allowed.join(", ")
        )))
    }
}

fn clean_sensitivity(labels: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(labels.len());
    for label in labels {
        if !SENSITIVITY.contains(&label.as_str()) {
            return Err(Error::Invalid(format!("sensitivity: unknown value {label:?}")));
        }
        if !out.contains(label) {
            out.push(label.clone());
        }
    }
    Ok(out)
}

fn check_accepted_by(accepted_by: &str) -> Result<()> {
    if !ACCEPTED_BY.contains(&accepted_by) {
        return Err(Error::Invalid(format!("unknown accepted_by {accepted_by}")));
    }
    Ok(())
}

fn check_lifecycle_status(status: &str) -> Result<()> {
    if status != "provisional" && status != "current" {
        return Err(Error::Invalid(format!(
            "new care plan status must be provisional or current, got {status}"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppointmentIn {
    pub profile_id: Uuid,
    pub title: String,
    #[serde(with = "pyjson::datetime")]
    pub starts_at: DateTime<FixedOffset>,
    #[serde(default, with = "pyjson::opt_datetime")]
    pub ends_at: Option<DateTime<FixedOffset>>,
    #[serde(default = "default_planned")]
    pub appointment_status: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub prep: Option<String>,
    #[serde(default)]
    pub visit_id: Option<Uuid>,
    #[serde(default, with = "pyjson::opt_datetime")]
    pub effective_at: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub sensitivity: Vec<String>,
}

impl AppointmentIn {
    pub fn validate(&self) -> Result<()> {
        let title = self.title.trim();
        if title.is_empty() {
            return Err(Error::Invalid("title: must not be blank".into()));
        }
        check_len("title", title, MAX_TEXT_LEN)?;
        crate::date_range::check("appointment", Some(self.starts_at), self.ends_at)?;
        check_allowed("appointment_status", &self.appointment_status, &APPOINTMENT_STATUSES)?;
        if let Some(provider) = clean_opt_text(self.provider.as_deref()) {
            check_len("provider", &provider, MAX_TEXT_LEN)?;
        }
        if let Some(location) = clean_opt_text(self.location.as_deref()) {
            check_len("location", &location, MAX_TEXT_LEN)?;
        }
        if let Some(prep) = clean_opt_text(self.prep.as_deref()) {
            check_len("prep", &prep, MAX_PREP_LEN)?;
        }
        clean_sensitivity(&self.sensitivity)?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SupplementPlanIn {
    pub profile_id: Uuid,
    pub name: String,
    pub decision: String,
    #[serde(default)]
    pub dose_text: Option<String>,
    #[serde(default)]
    pub schedule_text: Option<String>,
    #[serde(default)]
    pub reason_text: Option<String>,
    #[serde(default)]
    pub starts_on: Option<NaiveDate>,
    #[serde(default)]
    pub ends_on: Option<NaiveDate>,
    #[serde(default)]
    pub course_id: Option<Uuid>,
    #[serde(default, with = "pyjson::opt_datetime")]
    pub effective_at: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub sensitivity: Vec<String>,
}

impl SupplementPlanIn {
    pub fn validate(&self) -> Result<()> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(Error::Invalid("name: must not be blank".into()));
        }
        check_len("name", name, MAX_TEXT_LEN)?;
        check_allowed("decision", &self.decision, &SUPPLEMENT_DECISIONS)?;
        if let Some(dose) = clean_opt_text(self.dose_text.as_deref()) {
            check_len("dose_text", &dose, MAX_TEXT_LEN)?;
        }
        if let Some(schedule) = clean_opt_text(self.schedule_text.as_deref()) {
            check_len("schedule_text", &schedule, MAX_TEXT_LEN)?;
        }
        if let Some(reason) = clean_opt_text(self.reason_text.as_deref()) {
            check_len("reason_text", &reason, MAX_TEXT_LEN)?;
        }
        crate::date_range::check("supplement_plan", self.starts_on, self.ends_on)?;
        clean_sensitivity(&self.sensitivity)?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct CarePlanOptions {
    pub accepted_by: String,
    pub status: String,
    pub supersedes: Option<Uuid>,
    pub include_sensitive: bool,
    keep_link: bool,
}

impl CarePlanOptions {
    pub fn new(accepted_by: impl Into<String>, include_sensitive: bool) -> Self {
        Self {
            accepted_by: accepted_by.into(),
            status: "current".into(),
            supersedes: None,
            include_sensitive,
            keep_link: false,
        }
    }
}

/// A correction may carry forward a link from its locked previous version. This also works
/// when the link is withheld from the caller. Any newly supplied link requires normal validation.
pub struct CarePlanCorrection {
    pub include_sensitive: bool,
    pub keep_link: bool,
}

impl From<bool> for CarePlanCorrection {
    fn from(include_sensitive: bool) -> Self {
        Self {
            include_sensitive,
            keep_link: false,
        }
    }
}

fn previous_link(previous: &Map<String, Value>, field: &str) -> Option<Uuid> {
    previous
        .get(field)
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw).ok())
}

async fn validate_visit_link(
    conn: &mut PgConnection,
    profile_id: Uuid,
    visit_id: Uuid,
    include_sensitive: bool,
) -> Result<()> {
    let ok: Option<i32> = sqlx::query_scalar(
        "select 1 from encounter \
         where id = $1 and profile_id = $2 and status in ('current', 'superseded') \
         and ($3 or sensitivity = '{}')",
    )
    .bind(visit_id)
    .bind(profile_id)
    .bind(include_sensitive)
    .fetch_optional(conn)
    .await?;
    if ok.is_none() {
        return Err(Error::Invalid("visit_id: unknown or unavailable visit".into()));
    }
    Ok(())
}

async fn validate_course_link(
    conn: &mut PgConnection,
    profile_id: Uuid,
    course_id: Uuid,
    include_sensitive: bool,
) -> Result<()> {
    let ok: Option<i32> = sqlx::query_scalar(
        "select 1 from medication_statement \
         where id = $1 and profile_id = $2 and status in ('current', 'superseded') \
         and ($3 or sensitivity = '{}')",
    )
    .bind(course_id)
    .bind(profile_id)
    .bind(include_sensitive)
    .fetch_optional(conn)
    .await?;
    if ok.is_none() {
        return Err(Error::Invalid("course_id: unknown or unavailable course".into()));
    }
    Ok(())
}

/// Which of the given `visit_id`s are visible to a caller with `include_sensitive`.
pub async fn visible_visit_ids(
    conn: &mut PgConnection,
    profile_id: Uuid,
    ids: &[Uuid],
    include_sensitive: bool,
) -> Result<HashSet<Uuid>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let rows: Vec<Uuid> = sqlx::query_scalar(
        "select id from encounter where profile_id = $1 and id = any($2) \
         and ($3 or sensitivity = '{}')",
    )
    .bind(profile_id)
    .bind(ids)
    .bind(include_sensitive)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Which of the given `course_id`s are visible to a caller with `include_sensitive`.
pub async fn visible_course_ids(
    conn: &mut PgConnection,
    profile_id: Uuid,
    ids: &[Uuid],
    include_sensitive: bool,
) -> Result<HashSet<Uuid>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let rows: Vec<Uuid> = sqlx::query_scalar(
        "select id from medication_statement where profile_id = $1 and id = any($2) \
         and ($3 or sensitivity = '{}')",
    )
    .bind(profile_id)
    .bind(ids)
    .bind(include_sensitive)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().collect())
}

// ------------------------------------------------------------- appointments --

/// Save a version under the profile's record-writer lock of `appointment`, as [`crate::records::add_record`]
/// does.
pub async fn add_appointment(
    conn: &mut PgConnection,
    input: &AppointmentIn,
    src: &SrcRef,
    opts: CarePlanOptions,
) -> Result<Committed> {
    if conn.is_in_transaction() {
        crate::lock_set::lock_record_writers(&mut *conn, input.profile_id, &["appointment"]).await?;
        return insert_appointment(conn, input, src, opts).await;
    }
    let mut tx = conn.begin().await?;
    crate::lock_set::lock_record_writers(&mut tx, input.profile_id, &["appointment"]).await?;
    let committed = insert_appointment(&mut tx, input, src, opts).await?;
    tx.commit().await?;
    Ok(committed)
}

async fn insert_appointment(
    conn: &mut PgConnection,
    input: &AppointmentIn,
    src: &SrcRef,
    opts: CarePlanOptions,
) -> Result<Committed> {
    input.validate()?;
    check_accepted_by(&opts.accepted_by)?;
    check_lifecycle_status(&opts.status)?;
    if let Some(visit_id) = input.visit_id
        && !opts.keep_link
    {
        validate_visit_link(&mut *conn, input.profile_id, visit_id, opts.include_sensitive).await?;
    }
    let sensitivity = clean_sensitivity(&input.sensitivity)?;
    let src_id = ensure_src(&mut *conn, src, Some(input.profile_id)).await?;
    let effective_at = input.effective_at.unwrap_or(input.starts_at);
    let id: Uuid = sqlx::query_scalar(
        "insert into appointment ( \
           profile_id, title, starts_at, ends_at, appointment_status, \
           provider, location, prep, visit_id, effective_at, \
           src_id, accepted_by, status, supersedes, sensitivity \
         ) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
         returning id",
    )
    .bind(input.profile_id)
    .bind(input.title.trim())
    .bind(input.starts_at)
    .bind(input.ends_at)
    .bind(&input.appointment_status)
    .bind(clean_opt_text(input.provider.as_deref()))
    .bind(clean_opt_text(input.location.as_deref()))
    .bind(clean_opt_text(input.prep.as_deref()))
    .bind(input.visit_id)
    .bind(effective_at)
    .bind(&src_id)
    .bind(&opts.accepted_by)
    .bind(&opts.status)
    .bind(opts.supersedes)
    .bind(&sensitivity)
    .fetch_one(conn)
    .await?;
    Ok(Committed { id, src_id })
}

pub async fn supersede_appointment(
    conn: &mut PgConnection,
    previous_id: Uuid,
    input: &AppointmentIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
    correction: impl Into<CarePlanCorrection>,
) -> Result<Committed> {
    let correction = correction.into();
    let mut input = input.clone();
    input.validate()?;
    check_accepted_by(accepted_by)?;
    // One transaction (a savepoint inside the caller's) that takes the record-writer lock before the
    // row lock, as an archive batch takes them: the other way round the two wait for each other.
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    // The profile comes before the record, as a deletion takes them: the new version refers to the profile,
    // and the other way round the two wait for each other until the server aborts one.
    if !crate::access::lock_profile_for_key_share(&mut tx, input.profile_id).await? {
        return Err(Error::NotFound("No such appointment.".into()));
    }
    crate::lock_set::lock_record_writers(&mut tx, input.profile_id, &[APPOINTMENT_TABLE]).await?;
    let prev = lifecycle::lock_current(&mut tx, APPOINTMENT_TABLE, previous_id).await?;
    if prev.get("profile_id").and_then(Value::as_str) != Some(input.profile_id.to_string().as_str()) {
        return Err(Error::Lifecycle("appointment belongs to another profile".into()));
    }
    if correction.keep_link {
        input.visit_id = previous_link(&prev, "visit_id");
    }
    let reason = clean_opt_text(Some(reason)).unwrap_or_else(|| "corrected".into());
    lifecycle::mark_superseded(&mut tx, APPOINTMENT_TABLE, previous_id, Some(&reason)).await?;
    let mut opts = CarePlanOptions::new(accepted_by, correction.include_sensitive);
    opts.supersedes = Some(previous_id);
    opts.keep_link = correction.keep_link;
    let committed = add_appointment(&mut tx, &input, src, opts).await?;
    tx.commit().await?;
    Ok(committed)
}

pub async fn retract_appointment(conn: &mut PgConnection, appointment_id: Uuid, reason: &str) -> Result<()> {
    lifecycle::retract(conn, APPOINTMENT_TABLE, appointment_id, reason).await
}

pub async fn get_appointment(conn: &mut PgConnection, appointment_id: Uuid) -> Result<Option<Map<String, Value>>> {
    let row = sqlx::query("select * from appointment where id = $1")
        .bind(appointment_id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(pyjson::row_to_json).transpose()
}

pub async fn get_appointment_for_profile(
    conn: &mut PgConnection,
    appointment_id: Uuid,
    profile_id: Uuid,
    include_sensitive: bool,
) -> Result<Option<Map<String, Value>>> {
    let row = sqlx::query("select * from appointment where id = $1 and profile_id = $2 and ($3 or sensitivity = '{}')")
        .bind(appointment_id)
        .bind(profile_id)
        .bind(include_sensitive)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(pyjson::row_to_json).transpose()
}

pub async fn list_appointments(
    conn: &mut PgConnection,
    profile_id: Uuid,
    as_of: Option<DateTime<Utc>>,
    include_sensitive: bool,
    view: VersionView,
) -> Result<Vec<Map<String, Value>>> {
    let predicate = view.predicate("$2");
    let rows = sqlx::query(AssertSqlSafe(format!(
        "select * from appointment where profile_id = $1 and {predicate} \
         and ($3 or sensitivity = '{{}}') order by starts_at desc, id"
    )))
    .bind(profile_id)
    .bind(as_of)
    .bind(include_sensitive)
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|row| {
            let mut data = pyjson::row_to_json(row)?;
            if lifecycle::left_after(row.try_get("superseded_at")?, as_of) {
                data["status"] = Value::String("current".into());
                data["status_reason"] = Value::Null;
                data["superseded_at"] = Value::Null;
            }
            Ok(data)
        })
        .collect()
}

pub async fn appointment_history(conn: &mut PgConnection, appointment_id: Uuid) -> Result<Vec<Map<String, Value>>> {
    lifecycle::history(conn, APPOINTMENT_TABLE, appointment_id).await
}

// -------------------------------------------------------- supplement plans --

/// Save a version under the profile's record-writer lock of `supplement_plan`, as [`crate::records::add_record`]
/// does.
pub async fn add_supplement_plan(
    conn: &mut PgConnection,
    input: &SupplementPlanIn,
    src: &SrcRef,
    opts: CarePlanOptions,
) -> Result<Committed> {
    if conn.is_in_transaction() {
        crate::lock_set::lock_record_writers(&mut *conn, input.profile_id, &["supplement_plan"]).await?;
        return insert_supplement_plan(conn, input, src, opts).await;
    }
    let mut tx = conn.begin().await?;
    crate::lock_set::lock_record_writers(&mut tx, input.profile_id, &["supplement_plan"]).await?;
    let committed = insert_supplement_plan(&mut tx, input, src, opts).await?;
    tx.commit().await?;
    Ok(committed)
}

async fn insert_supplement_plan(
    conn: &mut PgConnection,
    input: &SupplementPlanIn,
    src: &SrcRef,
    opts: CarePlanOptions,
) -> Result<Committed> {
    input.validate()?;
    check_accepted_by(&opts.accepted_by)?;
    check_lifecycle_status(&opts.status)?;
    if let Some(course_id) = input.course_id
        && !opts.keep_link
    {
        validate_course_link(&mut *conn, input.profile_id, course_id, opts.include_sensitive).await?;
    }
    let sensitivity = clean_sensitivity(&input.sensitivity)?;
    let src_id = ensure_src(&mut *conn, src, Some(input.profile_id)).await?;
    let id: Uuid = sqlx::query_scalar(
        "insert into supplement_plan ( \
           profile_id, name, decision, dose_text, schedule_text, reason_text, \
           starts_on, ends_on, course_id, effective_at, \
           src_id, accepted_by, status, supersedes, sensitivity \
         ) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
         returning id",
    )
    .bind(input.profile_id)
    .bind(input.name.trim())
    .bind(&input.decision)
    .bind(clean_opt_text(input.dose_text.as_deref()))
    .bind(clean_opt_text(input.schedule_text.as_deref()))
    .bind(clean_opt_text(input.reason_text.as_deref()))
    .bind(input.starts_on)
    .bind(input.ends_on)
    .bind(input.course_id)
    .bind(input.effective_at)
    .bind(&src_id)
    .bind(&opts.accepted_by)
    .bind(&opts.status)
    .bind(opts.supersedes)
    .bind(&sensitivity)
    .fetch_one(conn)
    .await?;
    Ok(Committed { id, src_id })
}

pub async fn supersede_supplement_plan(
    conn: &mut PgConnection,
    previous_id: Uuid,
    input: &SupplementPlanIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
    correction: impl Into<CarePlanCorrection>,
) -> Result<Committed> {
    let correction = correction.into();
    let mut input = input.clone();
    input.validate()?;
    check_accepted_by(accepted_by)?;
    // One transaction (a savepoint inside the caller's) that takes the record-writer lock before the
    // row lock, as an archive batch takes them: the other way round the two wait for each other.
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    // The profile comes before the record, as a deletion takes them: the new version refers to the profile,
    // and the other way round the two wait for each other until the server aborts one.
    if !crate::access::lock_profile_for_key_share(&mut tx, input.profile_id).await? {
        return Err(Error::NotFound("No such supplement plan.".into()));
    }
    crate::lock_set::lock_record_writers(&mut tx, input.profile_id, &[SUPPLEMENT_PLAN_TABLE]).await?;
    let prev = lifecycle::lock_current(&mut tx, SUPPLEMENT_PLAN_TABLE, previous_id).await?;
    if prev.get("profile_id").and_then(Value::as_str) != Some(input.profile_id.to_string().as_str()) {
        return Err(Error::Lifecycle("supplement_plan belongs to another profile".into()));
    }
    if correction.keep_link {
        input.course_id = previous_link(&prev, "course_id");
    }
    let reason = clean_opt_text(Some(reason)).unwrap_or_else(|| "corrected".into());
    lifecycle::mark_superseded(&mut tx, SUPPLEMENT_PLAN_TABLE, previous_id, Some(&reason)).await?;
    let mut opts = CarePlanOptions::new(accepted_by, correction.include_sensitive);
    opts.supersedes = Some(previous_id);
    opts.keep_link = correction.keep_link;
    let committed = add_supplement_plan(&mut tx, &input, src, opts).await?;
    tx.commit().await?;
    Ok(committed)
}

pub async fn retract_supplement_plan(conn: &mut PgConnection, plan_id: Uuid, reason: &str) -> Result<()> {
    lifecycle::retract(conn, SUPPLEMENT_PLAN_TABLE, plan_id, reason).await
}

pub async fn get_supplement_plan(conn: &mut PgConnection, plan_id: Uuid) -> Result<Option<Map<String, Value>>> {
    let row = sqlx::query("select * from supplement_plan where id = $1")
        .bind(plan_id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(pyjson::row_to_json).transpose()
}

pub async fn get_supplement_plan_for_profile(
    conn: &mut PgConnection,
    plan_id: Uuid,
    profile_id: Uuid,
    include_sensitive: bool,
) -> Result<Option<Map<String, Value>>> {
    let row =
        sqlx::query("select * from supplement_plan where id = $1 and profile_id = $2 and ($3 or sensitivity = '{}')")
            .bind(plan_id)
            .bind(profile_id)
            .bind(include_sensitive)
            .fetch_optional(conn)
            .await?;
    row.as_ref().map(pyjson::row_to_json).transpose()
}

pub async fn list_supplement_plans(
    conn: &mut PgConnection,
    profile_id: Uuid,
    as_of: Option<DateTime<Utc>>,
    include_sensitive: bool,
    view: VersionView,
) -> Result<Vec<Map<String, Value>>> {
    let predicate = view.predicate("$2");
    let rows = sqlx::query(AssertSqlSafe(format!(
        "select * from supplement_plan where profile_id = $1 and {predicate} \
         and ($3 or sensitivity = '{{}}') order by recorded_at desc, id"
    )))
    .bind(profile_id)
    .bind(as_of)
    .bind(include_sensitive)
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|row| {
            let mut data = pyjson::row_to_json(row)?;
            if lifecycle::left_after(row.try_get("superseded_at")?, as_of) {
                data["status"] = Value::String("current".into());
                data["status_reason"] = Value::Null;
                data["superseded_at"] = Value::Null;
            }
            Ok(data)
        })
        .collect()
}

pub async fn supplement_plan_history(conn: &mut PgConnection, plan_id: Uuid) -> Result<Vec<Map<String, Value>>> {
    lifecycle::history(conn, SUPPLEMENT_PLAN_TABLE, plan_id).await
}
