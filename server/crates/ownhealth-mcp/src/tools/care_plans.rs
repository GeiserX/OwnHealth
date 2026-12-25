//! MCP v2 read views and reviewed `ChangeDomain` providers for appointments and supplement plans
//! (lane J).
//!
//! Reads reuse `list_records` with `kind: "appointment"` or `"supplement_plan"`, enforcing
//! `read:records`, `read:sensitive`, `visible_record_rows`, and linked-record visibility (`visit_id`
//! and `course_id` are emitted only as token-bound handles when the linked row is visible).
//!
//! Writes go through `propose_change` into review. Supplement plans always require review
//! (`SUPPLEMENT_PLAN_ALWAYS_REQUIRES_REVIEW`) and never alter the clinical medication list or drug
//! check.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use ownhealth_core::access::Permission;
use ownhealth_core::care_plans::{
    self as cp, APPOINTMENT_STATUSES, AppointmentIn, CarePlanKind, CarePlanOptions, MAX_PREP_LEN, MAX_TEXT_LEN,
    SUPPLEMENT_DECISIONS, SUPPLEMENT_PLAN_ALWAYS_REQUIRES_REVIEW, SupplementPlanIn,
};
use ownhealth_core::observations::SENSITIVITY;
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::review::{ChangeDraft, ChangeOp, McpChange};
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use super::change::{self, AppliedChange, ChangeContext, ChangeDomain, PreparedChange, ReviewContext};
use super::{Answer, Call, Fail, Keyset, ToolResult, source, visible_record_rows};
use crate::envelope::ToolError;
use crate::gate::{self, GenomeGate};
use crate::v2_contract as v2;

fn unknown_record() -> ToolError {
    ToolError::fix(
        "unknown",
        "This record is unavailable.",
        "Use a record ID from list_records.",
    )
}

fn unknown_change_target() -> ToolError {
    ToolError::fix(
        "unknown",
        "This record or source is unavailable.",
        "Use a record or source this token can read.",
    )
}

fn sensitive(value: Option<&Value>) -> bool {
    value.and_then(Value::as_array).is_some_and(|labels| !labels.is_empty())
}

fn linked_id(row: &Map<String, Value>, field: &str) -> Option<Uuid> {
    row.get(field).and_then(Value::as_str).and_then(|id| id.parse().ok())
}

fn linked_record(kind: CarePlanKind) -> (&'static str, &'static str) {
    match kind {
        CarePlanKind::Appointment => ("encounter", "visit"),
        CarePlanKind::SupplementPlan => ("medication_statement", "medication"),
    }
}

/// Include unavailable links when classifying a change for review. Live lookups can see rows
/// committed during this transaction. Historical and paginated reads supply a fixed cutoff and
/// judge the link's lifecycle at it, as the parent queries do: a link retracted after the cutoff
/// still shows, one retracted on or before it does not.
async fn linked_sources(
    conn: &mut PgConnection,
    kind: CarePlanKind,
    profile: Uuid,
    ids: &[Uuid],
    include_unavailable: bool,
    cutoff: Option<DateTime<Utc>>,
) -> ToolResult<Vec<(Uuid, String)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let (table, _) = linked_record(kind);
    let sql = format!(
        "select id, src_id from {table} where profile_id = $1 and id = any($2)
         and ($3 or ($4::timestamptz is null and status in ('current', 'superseded'))
              or (recorded_at <= $4 and status <> 'provisional'
                  and (status in ('current', 'superseded') or superseded_at > $4)))"
    );
    Ok(sqlx::query_as(AssertSqlSafe(sql))
        .bind(profile)
        .bind(ids)
        .bind(include_unavailable)
        .bind(cutoff)
        .fetch_all(conn)
        .await?)
}

async fn visible_link_ids(
    conn: &mut PgConnection,
    perm: &Permission,
    policy: GenomeGate,
    kind: CarePlanKind,
    ids: &[Uuid],
    cutoff: Option<DateTime<Utc>>,
) -> ToolResult<HashSet<Uuid>> {
    let rows = linked_sources(&mut *conn, kind, perm.profile.id, ids, false, cutoff).await?;
    let sources: Vec<_> = rows.iter().map(|(_, src)| src.clone()).collect();
    let hidden = gate::hidden_v2_record_sources(conn, perm, policy, &sources).await?;
    Ok(rows
        .into_iter()
        .filter(|(_, src)| !hidden.contains_key(src))
        .map(|(id, _)| id)
        .collect())
}

async fn link_is_visible(conn: &mut PgConnection, perm: &Permission, kind: CarePlanKind, id: Uuid) -> ToolResult<bool> {
    let rows = linked_sources(&mut *conn, kind, perm.profile.id, &[id], false, None).await?;
    let Some((_, src)) = rows.into_iter().next() else {
        return Ok(false);
    };
    Ok(gate::hidden_record_sources(conn, perm, &[src]).await?.is_empty())
}

async fn resolve_link_handle(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    kind: CarePlanKind,
    handle: &str,
) -> ToolResult<Uuid> {
    let (table, record_kind) = linked_record(kind);
    let id = if ctx.principal.identity_mode == "full" {
        Uuid::parse_str(handle).ok()
    } else {
        let sql = format!(
            "select id from {table} where profile_id = $1 and status in ('current', 'superseded')
             and ($2 or cardinality(sensitivity) = 0)"
        );
        let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(ctx.permission.profile.id)
            .bind(ctx.permission.may_read_sensitive("read:records"))
            .fetch_all(&mut *conn)
            .await?;
        ids.into_iter()
            .find(|id| v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, record_kind, *id) == handle)
    }
    .ok_or_else(unknown_change_target)?;
    if !link_is_visible(conn, ctx.permission, kind, id).await? {
        return Err(unknown_change_target().into());
    }
    Ok(id)
}

async fn care_change_sources(
    conn: &mut PgConnection,
    kind: CarePlanKind,
    profile: Uuid,
    target: Option<&(Uuid, Map<String, Value>)>,
    links: &[Uuid],
) -> ToolResult<Vec<String>> {
    let mut sources: Vec<_> = target
        .and_then(|(_, row)| change::record_source(row))
        .into_iter()
        .collect();
    sources.extend(
        linked_sources(conn, kind, profile, links, true, None)
            .await?
            .into_iter()
            .map(|(_, src)| src),
    );
    Ok(sources)
}

fn parse_date_range(call: &Call<'_>) -> ToolResult<(Option<NaiveDate>, Option<NaiveDate>)> {
    let date_arg = |name| {
        call.arg_str(name)
            .map(|value| v2::date(value).ok_or_else(|| Fail::from(v2::bad_input())))
            .transpose()
    };
    let (from, to) = (date_arg("from")?, date_arg("to")?);
    if from.zip(to).is_some_and(|(from, to)| from > to) {
        return Err(v2::bad_input().into());
    }
    Ok((from, to))
}

fn parse_cursor(call: &Call<'_>) -> ToolResult<Option<(String, String)>> {
    call.inner_cursor
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| v2::bad_cursor().into())
}

// --------------------------------------------------------- list_records: appointment --

#[derive(sqlx::FromRow)]
struct AppointmentRow {
    id: Uuid,
    title: String,
    starts_at: DateTime<Utc>,
    ends_at: Option<DateTime<Utc>>,
    appointment_status: String,
    provider: Option<String>,
    location: Option<String>,
    prep: Option<String>,
    visit_id: Option<Uuid>,
    effective_at: Option<DateTime<Utc>>,
    recorded_at: DateTime<Utc>,
    lifecycle: String,
    sensitivity: Vec<String>,
    src_id: String,
    src_kind: String,
}

impl AppointmentRow {
    fn view(&self, handle: &str, version: String, visit_handle: Option<String>) -> ToolResult<Value> {
        let origin = source::origin_for_kind(Some(&self.src_kind));
        let mut fields = Map::from_iter([
            ("title".into(), untrusted(Some(&self.title), origin)?),
            (
                "starts_at".into(),
                json!(self.starts_at.to_rfc3339_opts(SecondsFormat::Micros, true)),
            ),
            ("status".into(), json!(self.appointment_status)),
            ("sensitivity".into(), json!(self.sensitivity)),
        ]);
        if let Some(ends_at) = self.ends_at {
            fields.insert(
                "ends_at".into(),
                json!(ends_at.to_rfc3339_opts(SecondsFormat::Micros, true)),
            );
        }
        for (key, value) in [
            ("provider", &self.provider),
            ("location", &self.location),
            ("prep", &self.prep),
        ] {
            if let Some(value) = value {
                fields.insert(key.into(), untrusted(Some(value), origin)?);
            }
        }
        if let Some(visit_handle) = visit_handle {
            fields.insert("visit_id".into(), json!(visit_handle));
        }
        let mut view = json!({
            "id": handle,
            "version": version,
            "lifecycle": self.lifecycle,
            "recorded_at": self.recorded_at.to_rfc3339_opts(SecondsFormat::Micros, true),
            "fields": fields,
            "src": self.src_id,
        });
        if let Some(time) = self.effective_at {
            view["effective_at"] = json!(time);
        }
        Ok(view)
    }
}

fn appointment_sort_key(row: &Value) -> (&str, &str) {
    (
        row["fields"]["starts_at"].as_str().unwrap_or_default(),
        row["id"].as_str().unwrap_or_default(),
    )
}

fn appointment_cursor_key(row: &Value) -> Value {
    json!([row["fields"]["starts_at"], row["id"]])
}

pub async fn list_appointments(call: &mut Call<'_>) -> ToolResult<Answer> {
    let (from, to) = parse_date_range(call)?;
    let after = parse_cursor(call)?;
    let perm = call.perm()?;
    let profile = perm.profile.id;
    let include_sensitive = perm.may_read_sensitive("read:records");

    let rows = sqlx::query_as::<_, AppointmentRow>(
        "select a.id, a.title, a.starts_at, a.ends_at, a.appointment_status, \
         a.provider, a.location, a.prep, a.visit_id, a.effective_at, a.recorded_at, \
         case when a.superseded_at > $2 then 'current' else a.status end as lifecycle, \
         a.sensitivity, a.src_id, s.kind as src_kind \
         from appointment a join src s on s.id = a.src_id \
         where a.profile_id = $1 and a.recorded_at <= $2 and a.status <> 'provisional' \
         and ($3 or cardinality(a.sensitivity) = 0)",
    )
    .bind(profile)
    .bind(call.as_of.at_utc())
    .bind(include_sensitive)
    .fetch_all(&mut *call.conn)
    .await?;

    let visit_ids: Vec<Uuid> = rows.iter().filter_map(|r| r.visit_id).collect();
    let perm = call.perm()?.clone();
    let policy = call.gate()?;
    let visible_visits = visible_link_ids(
        &mut *call.conn,
        &perm,
        policy,
        CarePlanKind::Appointment,
        &visit_ids,
        call.as_of.at_utc(),
    )
    .await?;

    let secret = &call.rt.settings.secret_key;
    let mut records = Vec::with_capacity(rows.len());
    let mut backing = HashMap::new();
    for row in rows {
        let handle = v2::record_handle(secret, call.principal, "appointment", row.id);
        let version = v2::record_version(secret, call.principal, "appointment", row.id);
        let visit_handle = row
            .visit_id
            .filter(|id| visible_visits.contains(id))
            .map(|id| v2::record_handle(secret, call.principal, "visit", id));
        records.push(row.view(&handle, version, visit_handle)?);
        backing.insert(handle, (row.id, row.starts_at.date_naive()));
    }

    // Hidden sources, like sensitive rows, must not contribute to the visible counts.
    let (mut records, _) = visible_record_rows(call, records).await?;
    let wanted = call.arg_str("id");
    let lifecycle = call.arg_str("lifecycle").unwrap_or("current");
    records.retain(|row| {
        let (when, id) = appointment_sort_key(row);
        let date = backing.get(id).map(|(_, date)| *date);
        wanted.is_none_or(|wanted| wanted == id)
            && (lifecycle == "all" || (lifecycle == "current") == (row["lifecycle"] == "current"))
            && from.is_none_or(|from| date.is_some_and(|date| date >= from))
            && to.is_none_or(|to| date.is_some_and(|date| date <= to))
            && after.as_ref().is_none_or(|(after_when, after_id)| {
                when < after_when.as_str() || (when == after_when.as_str() && id > after_id.as_str())
            })
    });
    if wanted.is_some() && records.is_empty() {
        return Err(unknown_record().into());
    }
    records.sort_unstable_by(|a, b| {
        let (a_when, a_id) = appointment_sort_key(a);
        let (b_when, b_id) = appointment_sort_key(b);
        b_when.cmp(a_when).then_with(|| a_id.cmp(b_id))
    });
    let limit = v2::collection_limit(&call.args);
    let more = records.len() > limit;
    records.truncate(limit);
    super::records::add_corroborating(call, &perm, &mut records, &backing).await?;
    let audit = records
        .iter()
        .filter_map(|row| {
            let handle = row["id"].as_str()?;
            backing.get(handle).map(|(id, _)| (handle.to_owned(), *id))
        })
        .collect();

    let mut answer = Answer::new(Map::from_iter([
        ("kind".into(), json!("appointment")),
        ("records".into(), json!(records)),
    ]));
    answer.pageable = Some("records");
    answer.keyset = Some(Keyset {
        more,
        key: appointment_cursor_key,
    });
    answer.audit_record_handles = audit;
    answer.prune = false;
    Ok(answer)
}

// ----------------------------------------------------- list_records: supplement_plan --

#[derive(sqlx::FromRow)]
struct SupplementPlanRow {
    id: Uuid,
    name: String,
    decision: String,
    dose_text: Option<String>,
    schedule_text: Option<String>,
    reason_text: Option<String>,
    starts_on: Option<NaiveDate>,
    ends_on: Option<NaiveDate>,
    course_id: Option<Uuid>,
    effective_at: Option<DateTime<Utc>>,
    recorded_at: DateTime<Utc>,
    lifecycle: String,
    sensitivity: Vec<String>,
    src_id: String,
    src_kind: String,
}

impl SupplementPlanRow {
    fn view(&self, handle: &str, version: String, course_handle: Option<String>) -> ToolResult<Value> {
        let origin = source::origin_for_kind(Some(&self.src_kind));
        let mut fields = Map::from_iter([
            ("name".into(), untrusted(Some(&self.name), origin)?),
            ("decision".into(), json!(self.decision)),
            ("sensitivity".into(), json!(self.sensitivity)),
        ]);
        for (key, value) in [
            ("dose_text", &self.dose_text),
            ("schedule_text", &self.schedule_text),
            ("reason_text", &self.reason_text),
        ] {
            if let Some(value) = value {
                fields.insert(key.into(), untrusted(Some(value), origin)?);
            }
        }
        if let Some(starts_on) = self.starts_on {
            fields.insert("starts_on".into(), json!(starts_on));
        }
        if let Some(ends_on) = self.ends_on {
            fields.insert("ends_on".into(), json!(ends_on));
        }
        if let Some(course_handle) = course_handle {
            fields.insert("course_id".into(), json!(course_handle));
        }
        let mut view = json!({
            "id": handle,
            "version": version,
            "lifecycle": self.lifecycle,
            "recorded_at": self.recorded_at.to_rfc3339_opts(SecondsFormat::Micros, true),
            "fields": fields,
            "src": self.src_id,
        });
        if let Some(time) = self.effective_at {
            view["effective_at"] = json!(time);
        }
        Ok(view)
    }
}

fn supplement_sort_key(row: &Value) -> (&str, &str) {
    (
        row["recorded_at"].as_str().unwrap_or_default(),
        row["id"].as_str().unwrap_or_default(),
    )
}

fn supplement_cursor_key(row: &Value) -> Value {
    json!([row["recorded_at"], row["id"]])
}

pub async fn list_supplement_plans(call: &mut Call<'_>) -> ToolResult<Answer> {
    let (from, to) = parse_date_range(call)?;
    let after = parse_cursor(call)?;
    let perm = call.perm()?;
    let profile = perm.profile.id;
    let include_sensitive = perm.may_read_sensitive("read:records");

    let rows = sqlx::query_as::<_, SupplementPlanRow>(
        "select sp.id, sp.name, sp.decision, sp.dose_text, sp.schedule_text, sp.reason_text, \
         sp.starts_on, sp.ends_on, sp.course_id, sp.effective_at, sp.recorded_at, \
         case when sp.superseded_at > $2 then 'current' else sp.status end as lifecycle, \
         sp.sensitivity, sp.src_id, s.kind as src_kind \
         from supplement_plan sp join src s on s.id = sp.src_id \
         where sp.profile_id = $1 and sp.recorded_at <= $2 and sp.status <> 'provisional' \
         and ($3 or cardinality(sp.sensitivity) = 0)",
    )
    .bind(profile)
    .bind(call.as_of.at_utc())
    .bind(include_sensitive)
    .fetch_all(&mut *call.conn)
    .await?;

    let course_ids: Vec<Uuid> = rows.iter().filter_map(|r| r.course_id).collect();
    let perm = call.perm()?.clone();
    let policy = call.gate()?;
    let visible_courses = visible_link_ids(
        &mut *call.conn,
        &perm,
        policy,
        CarePlanKind::SupplementPlan,
        &course_ids,
        call.as_of.at_utc(),
    )
    .await?;

    let secret = &call.rt.settings.secret_key;
    let mut records = Vec::with_capacity(rows.len());
    let mut backing = HashMap::new();
    for row in rows {
        let handle = v2::record_handle(secret, call.principal, "supplement_plan", row.id);
        let version = v2::record_version(secret, call.principal, "supplement_plan", row.id);
        let course_handle = row
            .course_id
            .filter(|id| visible_courses.contains(id))
            .map(|id| v2::record_handle(secret, call.principal, "medication", id));
        records.push(row.view(&handle, version, course_handle)?);
        let date = row
            .starts_on
            .or_else(|| row.effective_at.map(|time| time.date_naive()))
            .unwrap_or_else(|| row.recorded_at.date_naive());
        backing.insert(handle, (row.id, date));
    }

    // Hidden sources, like sensitive rows, must not contribute to the visible counts.
    let (mut records, _) = visible_record_rows(call, records).await?;
    let wanted = call.arg_str("id");
    let lifecycle = call.arg_str("lifecycle").unwrap_or("current");
    records.retain(|row| {
        let (when, id) = supplement_sort_key(row);
        let date = backing.get(id).map(|(_, date)| *date);
        wanted.is_none_or(|wanted| wanted == id)
            && (lifecycle == "all" || (lifecycle == "current") == (row["lifecycle"] == "current"))
            && from.is_none_or(|from| date.is_some_and(|date| date >= from))
            && to.is_none_or(|to| date.is_some_and(|date| date <= to))
            && after.as_ref().is_none_or(|(after_when, after_id)| {
                when < after_when.as_str() || (when == after_when.as_str() && id > after_id.as_str())
            })
    });
    if wanted.is_some() && records.is_empty() {
        return Err(unknown_record().into());
    }
    records.sort_unstable_by(|a, b| {
        let (a_when, a_id) = supplement_sort_key(a);
        let (b_when, b_id) = supplement_sort_key(b);
        b_when.cmp(a_when).then_with(|| a_id.cmp(b_id))
    });
    let limit = v2::collection_limit(&call.args);
    let more = records.len() > limit;
    records.truncate(limit);
    super::records::add_corroborating(call, &perm, &mut records, &backing).await?;
    let audit = records
        .iter()
        .filter_map(|row| {
            let handle = row["id"].as_str()?;
            backing.get(handle).map(|(id, _)| (handle.to_owned(), *id))
        })
        .collect();

    let mut answer = Answer::new(Map::from_iter([
        ("kind".into(), json!("supplement_plan")),
        ("records".into(), json!(records)),
    ]));
    answer.pageable = Some("records");
    answer.keyset = Some(Keyset {
        more,
        key: supplement_cursor_key,
    });
    answer.audit_record_handles = audit;
    answer.prune = false;
    Ok(answer)
}

// --------------------------------------------------- ChangeDomain: appointment --

pub static APPOINTMENT: ChangeDomain = ChangeDomain {
    kind: "appointment",
    available: |perm| perm.has("read:records") && perm.can("write"),
    action: |_| "write",
    fields_schema: appointment_schema,
    authorize: |conn, ctx, draft| Box::pin(async move { appointment_permission(conn, ctx, draft).await }),
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let candidate = prepare_appointment(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                shown_checks: None,
                document: None,
                payload: McpChange {
                    draft,
                    category: "read:records".into(),
                    sensitive: candidate.sensitive,
                    manage: false,
                    checks: Vec::new(),
                    previous_fields: candidate.before,
                    next_fields: None,
                    required_documents: Vec::new(),
                    replaces_note: None,
                    unassessed_checks: None,
                },
                sources: candidate.sources,
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_appointment(conn, ctx, change).await }),
};

/// Fields a new care-plan record must carry, by record kind. Corrections stay partial.
pub const ADD_REQUIRED: [(&str, &[&str]); 2] = [
    ("appointment", &["title", "starts_at"]),
    ("supplement_plan", &["name", "decision"]),
];

const APPOINTMENT_FIELDS: &[&str] = &[
    "title",
    "starts_at",
    "ends_at",
    "status",
    "provider",
    "location",
    "prep",
    "visit_id",
    "effective_at",
    "sensitivity",
];

fn sensitivity_schema() -> Value {
    json!({
        "type": "array",
        "uniqueItems": true,
        "items": {"enum": SENSITIVITY},
    })
}

fn appointment_schema() -> Value {
    let optional_text = json!({"type": ["string", "null"], "minLength": 1, "maxLength": MAX_TEXT_LEN});
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "title": {"type": "string", "minLength": 1, "maxLength": MAX_TEXT_LEN},
            "starts_at": {"type": "string", "format": "date-time"},
            "ends_at": {"type": ["string", "null"], "format": "date-time"},
            "status": {"type": "string", "enum": APPOINTMENT_STATUSES},
            "provider": optional_text,
            "location": optional_text,
            "prep": {"type": ["string", "null"], "minLength": 1, "maxLength": MAX_PREP_LEN},
            "visit_id": {"type": ["string", "null"], "minLength": 1, "maxLength": 128},
            "effective_at": {"type": ["string", "null"], "format": "date-time"},
            "sensitivity": sensitivity_schema(),
        }
    })
}

async fn appointment_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<Option<(Uuid, Map<String, Value>)>> {
    let Some(target) = &draft.target else { return Ok(None) };
    let profile_id = ctx.permission.profile.id;
    let include_sensitive = ctx.permission.may_read_sensitive("read:records");
    let id = if ctx.principal.identity_mode == "full" {
        Uuid::parse_str(&target.id).ok()
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "select id from appointment where profile_id = $1 and ($2 or cardinality(sensitivity) = 0)",
        )
        .bind(profile_id)
        .bind(include_sensitive)
        .fetch_all(&mut *conn)
        .await?;
        ids.into_iter().find(|id| {
            v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, "appointment", *id) == target.id
        })
    }
    .ok_or_else(unknown_change_target)?;

    let row = cp::get_appointment_for_profile(conn, id, profile_id, include_sensitive)
        .await?
        .ok_or_else(unknown_change_target)?;
    if !change::target_is_visible(conn, ctx.permission, &row).await? {
        return Err(unknown_change_target().into());
    }
    Ok(Some((id, row)))
}

async fn appointment_permission(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<()> {
    if !ctx.permission.has("read:records") || !ctx.permission.can("write") {
        return Err(v2::scope_missing_on(ctx.permission, &["read:records", v2::WRITE_GRANT]).into());
    }
    let new_labels = draft.fields.as_ref().and_then(|fields| fields.get("sensitivity"));
    if sensitive(new_labels) && !ctx.permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing_on(ctx.permission, &["read:records", "read:sensitive"]).into());
    }
    appointment_target(&mut *conn, ctx, draft).await?;
    if let Some(visit_val) = draft.fields.as_ref().and_then(|fields| fields.get("visit_id")) {
        match visit_val {
            Value::Null => {}
            Value::String(handle) => {
                resolve_link_handle(&mut *conn, ctx, CarePlanKind::Appointment, handle).await?;
            }
            _ => return Err(v2::bad_input().into()),
        }
    }
    Ok(())
}

struct AppointmentChange {
    target: Option<Uuid>,
    record: Option<AppointmentIn>,
    before: Map<String, Value>,
    sensitive: bool,
    sources: Vec<String>,
    explicit_visit_id: Option<Uuid>,
}

async fn prepare_appointment(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<AppointmentChange> {
    let old = appointment_target(&mut *conn, ctx, draft).await?;
    let profile_id = ctx.permission.profile.id;

    let previous_visit_id = old.as_ref().and_then(|(_, row)| linked_id(row, "visit_id"));
    let mut before = Map::new();
    let mut model = Map::new();
    if let Some((id, row)) = &old
        && let Some(target) = &draft.target
    {
        if row["status"] != "current"
            || target.version != v2::record_version(&ctx.runtime.settings.secret_key, ctx.principal, "appointment", *id)
        {
            return Err(v2::stale_version().into());
        }
        for col in [
            "title",
            "starts_at",
            "ends_at",
            "appointment_status",
            "provider",
            "location",
            "prep",
            "visit_id",
            "effective_at",
            "sensitivity",
        ] {
            if let Some(value) = row.get(col) {
                model.insert(col.into(), value.clone());
                match col {
                    "appointment_status" => {
                        before.insert("status".into(), value.clone());
                    }
                    "visit_id" => {
                        if let Some(vid) = previous_visit_id
                            && link_is_visible(&mut *conn, ctx.permission, CarePlanKind::Appointment, vid).await?
                        {
                            let h = v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, "visit", vid);
                            before.insert("visit_id".into(), json!(h));
                        }
                    }
                    other => {
                        before.insert(other.into(), value.clone());
                    }
                }
            }
        }
    }

    let was_sensitive = sensitive(before.get("sensitivity"));
    let mut explicit_visit_id = None;
    if let Some(patch) = &draft.fields {
        for (key, value) in patch {
            if !APPOINTMENT_FIELDS.contains(&key.as_str()) {
                return Err(v2::bad_input().into());
            }
            match key.as_str() {
                "title" => {
                    let Some(text) = value.as_str() else {
                        return Err(v2::bad_input().into());
                    };
                    if text.trim().is_empty() || text.chars().count() > MAX_TEXT_LEN {
                        return Err(v2::bad_input().into());
                    }
                    model.insert("title".into(), value.clone());
                }
                "starts_at" => {
                    let Some(text) = value.as_str() else {
                        return Err(v2::bad_input().into());
                    };
                    if v2::instant(text).is_none() {
                        return Err(v2::bad_input().into());
                    }
                    model.insert("starts_at".into(), value.clone());
                }
                "ends_at" | "effective_at" => {
                    if let Some(text) = value.as_str() {
                        if v2::instant(text).is_none() {
                            return Err(v2::bad_input().into());
                        }
                    } else if !value.is_null() {
                        return Err(v2::bad_input().into());
                    }
                    model.insert(key.clone(), value.clone());
                }
                "status" => {
                    let Some(text) = value.as_str() else {
                        return Err(v2::bad_input().into());
                    };
                    if !APPOINTMENT_STATUSES.contains(&text) {
                        return Err(v2::bad_input().into());
                    }
                    model.insert("appointment_status".into(), value.clone());
                }
                "provider" | "location" => {
                    if let Some(text) = value.as_str() {
                        if text.trim().is_empty() || text.chars().count() > MAX_TEXT_LEN {
                            return Err(v2::bad_input().into());
                        }
                    } else if !value.is_null() {
                        return Err(v2::bad_input().into());
                    }
                    model.insert(key.clone(), value.clone());
                }
                "prep" => {
                    if let Some(text) = value.as_str() {
                        if text.trim().is_empty() || text.chars().count() > MAX_PREP_LEN {
                            return Err(v2::bad_input().into());
                        }
                    } else if !value.is_null() {
                        return Err(v2::bad_input().into());
                    }
                    model.insert("prep".into(), value.clone());
                }
                "visit_id" => match value {
                    Value::Null => {
                        model.insert("visit_id".into(), Value::Null);
                    }
                    Value::String(handle) => {
                        let resolved = resolve_link_handle(&mut *conn, ctx, CarePlanKind::Appointment, handle).await?;
                        explicit_visit_id = Some(resolved);
                        model.insert("visit_id".into(), json!(resolved));
                    }
                    _ => return Err(v2::bad_input().into()),
                },
                "sensitivity" => {
                    let Some(items) = value.as_array() else {
                        return Err(v2::bad_input().into());
                    };
                    for item in items {
                        if item.as_str().is_none_or(|s| !SENSITIVITY.contains(&s)) {
                            return Err(v2::bad_input().into());
                        }
                    }
                    model.insert("sensitivity".into(), value.clone());
                }
                _ => return Err(v2::bad_input().into()),
            }
        }
        before.retain(|key, _| patch.contains_key(key) || matches!(key.as_str(), "title" | "starts_at" | "status"));
    }

    let links: Vec<_> = previous_visit_id.into_iter().chain(explicit_visit_id).collect();
    let sources = care_change_sources(conn, CarePlanKind::Appointment, profile_id, old.as_ref(), &links).await?;
    let is_sensitive = was_sensitive
        || sensitive(model.get("sensitivity"))
        || change::sources_require_sensitive_review(conn, ctx.permission, &sources).await?;
    let record = if draft.op == ChangeOp::Retract {
        None
    } else {
        model.insert("profile_id".into(), json!(profile_id));
        let input: AppointmentIn = serde_json::from_value(Value::Object(model)).map_err(|_| v2::bad_input())?;
        input.validate().map_err(v2::invalid_model)?;
        Some(input)
    };
    Ok(AppointmentChange {
        target: old.map(|(id, _)| id),
        record,
        before,
        sensitive: is_sensitive,
        sources,
        explicit_visit_id,
    })
}

async fn apply_appointment(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    if let Some((id, _)) = appointment_target(&mut *conn, &ctx.proposer, &change.draft).await? {
        // The record-writer lock comes before the row, as a correction by hand takes them:
        // the other way round the two wait for each other until the server aborts one.
        let profile = ctx.proposer.permission.profile.id;
        ownhealth_core::lock_set::lock_record_writers(&mut *conn, profile, &["appointment"]).await?;
        sqlx::query("select id from appointment where id = $1 for update")
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    let candidate = prepare_appointment(&mut *conn, &ctx.proposer, &change.draft).await?;
    let reviewer_sens = ctx.reviewer_permission.may_read_sensitive("read:records");
    if (candidate.sensitive && !reviewer_sens)
        || !gate::hidden_record_sources(&mut *conn, ctx.reviewer_permission, &candidate.sources)
            .await?
            .is_empty()
    {
        return Err(v2::scope_missing().into());
    }
    let profile_id = ctx.proposer.permission.profile.id;
    // The proposer and reviewer passed the link's source gate. An inherited link can be preserved
    // even when only the reviewer can see it.
    let link_include_sensitive = candidate.explicit_visit_id.is_none()
        || (ctx.proposer.permission.may_read_sensitive("read:records") && reviewer_sens);
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let source = SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(profile_id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    };
    let (id, src) = match (candidate.target, candidate.record) {
        (None, Some(record)) => {
            let result = cp::add_appointment(
                conn,
                &record,
                &SrcRef::New(source),
                CarePlanOptions::new("person", link_include_sensitive),
            )
            .await?;
            (result.id, result.src_id)
        }
        (Some(id), Some(record)) => {
            let result = cp::supersede_appointment(
                conn,
                id,
                &record,
                &SrcRef::New(source),
                "person",
                reason,
                cp::CarePlanCorrection {
                    include_sensitive: link_include_sensitive,
                    keep_link: change
                        .draft
                        .fields
                        .as_ref()
                        .is_none_or(|fields| !fields.contains_key("visit_id")),
                },
            )
            .await?;
            (result.id, result.src_id)
        }
        (Some(id), None) => {
            cp::retract_appointment(&mut *conn, id, reason).await?;
            (id, create_src(conn, &source).await?)
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}

// ----------------------------------------------- ChangeDomain: supplement_plan --

pub static SUPPLEMENT_PLAN: ChangeDomain = ChangeDomain {
    kind: "supplement_plan",
    available: |perm| perm.has("read:records") && perm.can("write"),
    action: |_| "write",
    fields_schema: supplement_plan_schema,
    authorize: |conn, ctx, draft| Box::pin(async move { supplement_plan_permission(conn, ctx, draft).await }),
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            const {
                assert!(SUPPLEMENT_PLAN_ALWAYS_REQUIRES_REVIEW);
            }
            debug_assert!(CarePlanKind::SupplementPlan.always_requires_review());
            let candidate = prepare_supplement_plan(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                shown_checks: None,
                document: None,
                payload: McpChange {
                    draft,
                    category: "read:records".into(),
                    sensitive: candidate.sensitive,
                    manage: false,
                    checks: Vec::new(),
                    previous_fields: candidate.before,
                    next_fields: None,
                    required_documents: Vec::new(),
                    replaces_note: None,
                    unassessed_checks: None,
                },
                sources: candidate.sources,
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_supplement_plan(conn, ctx, change).await }),
};

const SUPPLEMENT_PLAN_FIELDS: &[&str] = &[
    "name",
    "decision",
    "dose_text",
    "schedule_text",
    "reason_text",
    "starts_on",
    "ends_on",
    "course_id",
    "effective_at",
    "sensitivity",
];

fn supplement_plan_schema() -> Value {
    let optional_text = json!({"type": ["string", "null"], "minLength": 1, "maxLength": MAX_TEXT_LEN});
    let optional_date = json!({"type": ["string", "null"], "format": "date"});
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "name": {"type": "string", "minLength": 1, "maxLength": MAX_TEXT_LEN},
            "decision": {"type": "string", "enum": SUPPLEMENT_DECISIONS},
            "dose_text": optional_text,
            "schedule_text": optional_text,
            "reason_text": optional_text,
            "starts_on": optional_date,
            "ends_on": optional_date,
            "course_id": {"type": ["string", "null"], "minLength": 1, "maxLength": 128},
            "effective_at": {"type": ["string", "null"], "format": "date-time"},
            "sensitivity": sensitivity_schema(),
        }
    })
}

async fn supplement_plan_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<Option<(Uuid, Map<String, Value>)>> {
    let Some(target) = &draft.target else { return Ok(None) };
    let profile_id = ctx.permission.profile.id;
    let include_sensitive = ctx.permission.may_read_sensitive("read:records");
    let id = if ctx.principal.identity_mode == "full" {
        Uuid::parse_str(&target.id).ok()
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "select id from supplement_plan where profile_id = $1 and ($2 or cardinality(sensitivity) = 0)",
        )
        .bind(profile_id)
        .bind(include_sensitive)
        .fetch_all(&mut *conn)
        .await?;
        ids.into_iter().find(|id| {
            v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, "supplement_plan", *id) == target.id
        })
    }
    .ok_or_else(unknown_change_target)?;

    let row = cp::get_supplement_plan_for_profile(conn, id, profile_id, include_sensitive)
        .await?
        .ok_or_else(unknown_change_target)?;
    if !change::target_is_visible(conn, ctx.permission, &row).await? {
        return Err(unknown_change_target().into());
    }
    Ok(Some((id, row)))
}

async fn supplement_plan_permission(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<()> {
    if !ctx.permission.has("read:records") || !ctx.permission.can("write") {
        return Err(v2::scope_missing_on(ctx.permission, &["read:records", v2::WRITE_GRANT]).into());
    }
    let new_labels = draft.fields.as_ref().and_then(|fields| fields.get("sensitivity"));
    if sensitive(new_labels) && !ctx.permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing_on(ctx.permission, &["read:records", "read:sensitive"]).into());
    }
    supplement_plan_target(&mut *conn, ctx, draft).await?;
    if let Some(course_val) = draft.fields.as_ref().and_then(|fields| fields.get("course_id")) {
        match course_val {
            Value::Null => {}
            Value::String(handle) => {
                resolve_link_handle(&mut *conn, ctx, CarePlanKind::SupplementPlan, handle).await?;
            }
            _ => return Err(v2::bad_input().into()),
        }
    }
    Ok(())
}

struct SupplementPlanChange {
    target: Option<Uuid>,
    record: Option<SupplementPlanIn>,
    before: Map<String, Value>,
    sensitive: bool,
    sources: Vec<String>,
    explicit_course_id: Option<Uuid>,
}

async fn prepare_supplement_plan(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<SupplementPlanChange> {
    let old = supplement_plan_target(&mut *conn, ctx, draft).await?;
    let profile_id = ctx.permission.profile.id;

    let previous_course_id = old.as_ref().and_then(|(_, row)| linked_id(row, "course_id"));
    let mut before = Map::new();
    let mut model = Map::new();
    if let Some((id, row)) = &old
        && let Some(target) = &draft.target
    {
        if row["status"] != "current"
            || target.version
                != v2::record_version(&ctx.runtime.settings.secret_key, ctx.principal, "supplement_plan", *id)
        {
            return Err(v2::stale_version().into());
        }
        for col in SUPPLEMENT_PLAN_FIELDS {
            if let Some(value) = row.get(*col) {
                model.insert((*col).into(), value.clone());
                if *col == "course_id" {
                    if let Some(cid) = previous_course_id
                        && link_is_visible(&mut *conn, ctx.permission, CarePlanKind::SupplementPlan, cid).await?
                    {
                        let h = v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, "medication", cid);
                        before.insert("course_id".into(), json!(h));
                    }
                } else {
                    before.insert((*col).into(), value.clone());
                }
            }
        }
    }

    let was_sensitive = sensitive(before.get("sensitivity"));
    let mut explicit_course_id = None;
    if let Some(patch) = &draft.fields {
        for (key, value) in patch {
            if !SUPPLEMENT_PLAN_FIELDS.contains(&key.as_str()) {
                return Err(v2::bad_input().into());
            }
            match key.as_str() {
                "name" => {
                    let Some(text) = value.as_str() else {
                        return Err(v2::bad_input().into());
                    };
                    if text.trim().is_empty() || text.chars().count() > MAX_TEXT_LEN {
                        return Err(v2::bad_input().into());
                    }
                    model.insert("name".into(), value.clone());
                }
                "decision" => {
                    let Some(text) = value.as_str() else {
                        return Err(v2::bad_input().into());
                    };
                    if !SUPPLEMENT_DECISIONS.contains(&text) {
                        return Err(v2::bad_input().into());
                    }
                    model.insert("decision".into(), value.clone());
                }
                "dose_text" | "schedule_text" | "reason_text" => {
                    if let Some(text) = value.as_str() {
                        if text.trim().is_empty() || text.chars().count() > MAX_TEXT_LEN {
                            return Err(v2::bad_input().into());
                        }
                    } else if !value.is_null() {
                        return Err(v2::bad_input().into());
                    }
                    model.insert(key.clone(), value.clone());
                }
                "starts_on" | "ends_on" => {
                    if let Some(text) = value.as_str() {
                        if v2::date(text).is_none() {
                            return Err(v2::bad_input().into());
                        }
                    } else if !value.is_null() {
                        return Err(v2::bad_input().into());
                    }
                    model.insert(key.clone(), value.clone());
                }
                "effective_at" => {
                    if let Some(text) = value.as_str() {
                        if v2::instant(text).is_none() {
                            return Err(v2::bad_input().into());
                        }
                    } else if !value.is_null() {
                        return Err(v2::bad_input().into());
                    }
                    model.insert("effective_at".into(), value.clone());
                }
                "course_id" => match value {
                    Value::Null => {
                        model.insert("course_id".into(), Value::Null);
                    }
                    Value::String(handle) => {
                        let resolved =
                            resolve_link_handle(&mut *conn, ctx, CarePlanKind::SupplementPlan, handle).await?;
                        explicit_course_id = Some(resolved);
                        model.insert("course_id".into(), json!(resolved));
                    }
                    _ => return Err(v2::bad_input().into()),
                },
                "sensitivity" => {
                    let Some(items) = value.as_array() else {
                        return Err(v2::bad_input().into());
                    };
                    for item in items {
                        if item.as_str().is_none_or(|s| !SENSITIVITY.contains(&s)) {
                            return Err(v2::bad_input().into());
                        }
                    }
                    model.insert("sensitivity".into(), value.clone());
                }
                _ => return Err(v2::bad_input().into()),
            }
        }
        before.retain(|key, _| patch.contains_key(key) || matches!(key.as_str(), "name" | "decision"));
    }

    let links: Vec<_> = previous_course_id.into_iter().chain(explicit_course_id).collect();
    let sources = care_change_sources(conn, CarePlanKind::SupplementPlan, profile_id, old.as_ref(), &links).await?;
    let is_sensitive = was_sensitive
        || sensitive(model.get("sensitivity"))
        || change::sources_require_sensitive_review(conn, ctx.permission, &sources).await?;
    let record = if draft.op == ChangeOp::Retract {
        None
    } else {
        model.insert("profile_id".into(), json!(profile_id));
        let input: SupplementPlanIn = serde_json::from_value(Value::Object(model)).map_err(|_| v2::bad_input())?;
        input.validate().map_err(v2::invalid_model)?;
        Some(input)
    };
    Ok(SupplementPlanChange {
        target: old.map(|(id, _)| id),
        record,
        before,
        sensitive: is_sensitive,
        sources,
        explicit_course_id,
    })
}

async fn apply_supplement_plan(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    if let Some((id, _)) = supplement_plan_target(&mut *conn, &ctx.proposer, &change.draft).await? {
        // The record-writer lock comes before the row, as a correction by hand takes them:
        // the other way round the two wait for each other until the server aborts one.
        let profile = ctx.proposer.permission.profile.id;
        ownhealth_core::lock_set::lock_record_writers(&mut *conn, profile, &["supplement_plan"]).await?;
        sqlx::query("select id from supplement_plan where id = $1 for update")
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    let candidate = prepare_supplement_plan(&mut *conn, &ctx.proposer, &change.draft).await?;
    let reviewer_sens = ctx.reviewer_permission.may_read_sensitive("read:records");
    if (candidate.sensitive && !reviewer_sens)
        || !gate::hidden_record_sources(&mut *conn, ctx.reviewer_permission, &candidate.sources)
            .await?
            .is_empty()
    {
        return Err(v2::scope_missing().into());
    }
    let profile_id = ctx.proposer.permission.profile.id;
    // The proposer and reviewer passed the link's source gate. An inherited link can be preserved
    // even when only the reviewer can see it.
    let link_include_sensitive = candidate.explicit_course_id.is_none()
        || (ctx.proposer.permission.may_read_sensitive("read:records") && reviewer_sens);
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let source = SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(profile_id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    };
    let (id, src) = match (candidate.target, candidate.record) {
        (None, Some(record)) => {
            let result = cp::add_supplement_plan(
                conn,
                &record,
                &SrcRef::New(source),
                CarePlanOptions::new("person", link_include_sensitive),
            )
            .await?;
            (result.id, result.src_id)
        }
        (Some(id), Some(record)) => {
            let result = cp::supersede_supplement_plan(
                conn,
                id,
                &record,
                &SrcRef::New(source),
                "person",
                reason,
                cp::CarePlanCorrection {
                    include_sensitive: link_include_sensitive,
                    keep_link: change
                        .draft
                        .fields
                        .as_ref()
                        .is_none_or(|fields| !fields.contains_key("course_id")),
                },
            )
            .await?;
            (result.id, result.src_id)
        }
        (Some(id), None) => {
            cp::retract_supplement_plan(&mut *conn, id, reason).await?;
            (id, create_src(conn, &source).await?)
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}
