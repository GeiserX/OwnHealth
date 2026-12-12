//! Appointments and supplement plans (MCP v2 lane J).
//!
//! Reads require `read:records` and write one audit event. Writes require the role action `write`
//! and a browser session: personal access tokens and OAuth tokens are refused here (AI writes go
//! through MCP `propose_change` into review, and supplement plans always require review).

use std::collections::HashSet;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, FixedOffset, NaiveDate};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Permission, Principal, PrincipalKind};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::care_plans::{self as cp, AppointmentIn, CarePlanCorrection, CarePlanOptions, SupplementPlanIn};
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::pyjson;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::ApiError;
use crate::extract::Caller;
use crate::validate::pydantic_datetimes;

pub fn router() -> Router<Runtime> {
    Router::new()
        .route(
            "/profiles/{p}/appointments",
            get(list_appointments).post(add_appointment),
        )
        .route("/profiles/{p}/appointments/{appointment_id}", get(read_appointment))
        .route(
            "/profiles/{p}/appointments/{appointment_id}/correct",
            post(correct_appointment),
        )
        .route(
            "/profiles/{p}/appointments/{appointment_id}/retract",
            post(retract_appointment),
        )
        .route(
            "/profiles/{p}/supplement-plans",
            get(list_supplement_plans).post(add_supplement_plan),
        )
        .route("/profiles/{p}/supplement-plans/{plan_id}", get(read_supplement_plan))
        .route(
            "/profiles/{p}/supplement-plans/{plan_id}/correct",
            post(correct_supplement_plan),
        )
        .route(
            "/profiles/{p}/supplement-plans/{plan_id}/retract",
            post(retract_supplement_plan),
        )
}

type Answer = Result<(StatusCode, Json<Value>), ApiError>;

const LINK_READ_ONLY: &str =
    "Only someone who can see every record can change this link. You can retract this version and add a new one.";

pub fn phrases() -> Value {
    json!({"link_read_only": LINK_READ_ONLY})
}

fn bad_input(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", message)
}

fn unknown(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "unknown", message)
}

fn via(p: &Principal) -> &'static str {
    if p.kind == PrincipalKind::Token { "api" } else { "ui" }
}

async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    action: &str,
    rtype: &str,
    ids: &[String],
) -> Result<(), ApiError> {
    let mut ev = AuditEvent::new(principal.actor_kind(), via(principal), action);
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.tool = Some("care_plans".into());
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some(rtype.into());
    ev.resource_ids = Some(ids.to_vec());
    ev.rows_out = Some(i32::try_from(ids.len()).unwrap_or(i32::MAX));
    write_audit(conn, &ev).await?;
    Ok(())
}

async fn writer(conn: &mut PgConnection, caller: &Caller, p: &str) -> Result<Permission, ApiError> {
    Ok(caller.require(conn, p, None, Some("write")).await?.own_only())
}

/// Linking needs `read:records`: a writer who cannot read records cannot see visits or courses, so it
/// cannot set a link and never sees one. Decided from the permission and request alone, so the refusal
/// is the same whether or not the named record exists.
fn reject_link_without_read(body: &Map<String, Value>, perm: &Permission) -> Result<(), ApiError> {
    if !perm.has("read:records") && (body.contains_key("visit_id") || body.contains_key("course_id")) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "care_plan_link_read_only",
            LINK_READ_ONLY,
        ));
    }
    Ok(())
}

fn uuid_param(label: &str, raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| bad_input(format!("{label}: must be a valid UUID.")))
}

fn body_object(body: Result<Json<Value>, JsonRejection>) -> Result<Map<String, Value>, ApiError> {
    match body {
        Ok(Json(Value::Object(m))) => Ok(m),
        Ok(Json(_)) => Err(bad_input("Request body must be a JSON object.")),
        Err(e) => Err(bad_input(format!("Invalid JSON body: {e}"))),
    }
}

fn param<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
    q.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn bool_param(q: &[(String, String)], key: &str) -> Result<bool, ApiError> {
    match param(q, key).map(str::to_ascii_lowercase).as_deref() {
        None => Ok(false),
        Some("1" | "true" | "t" | "yes" | "y" | "on") => Ok(true),
        Some("0" | "false" | "f" | "no" | "n" | "off") => Ok(false),
        Some(_) => Err(bad_input(format!("{key}: must be a boolean."))),
    }
}

fn id_of(row: &Map<String, Value>) -> String {
    row.get("id").and_then(Value::as_str).unwrap_or_default().to_string()
}

fn manual_src(principal: &Principal, profile_id: Uuid) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(profile_id),
        label: Some("manual".into()),
        ..SrcIn::manual(principal.user_id)
    })
}

fn check_sensitivity(labels: &[String], perm: &Permission) -> Result<(), ApiError> {
    if !labels.is_empty() && !perm.may_read_sensitive("read:records") {
        return Err(ownhealth_core::Error::access_denied("insufficient_scope", "This needs read:sensitive.").into());
    }
    Ok(())
}

fn prev_sensitivity(previous: &Map<String, Value>) -> Vec<String> {
    previous
        .get("sensitivity")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect())
        .unwrap_or_default()
}

fn parse_sensitivity(
    body: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
) -> Result<Vec<String>, ApiError> {
    match body.get("sensitivity") {
        None => Ok(previous.map(prev_sensitivity).unwrap_or_default()),
        Some(Value::Null) => Ok(previous.map(prev_sensitivity).unwrap_or_default()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| bad_input("sensitivity: each entry must be a string."))?;
                out.push(s.to_string());
            }
            Ok(out)
        }
        Some(_) => Err(bad_input("sensitivity: must be an array of strings.")),
    }
}

fn req_string(body: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    body.get(key)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| bad_input(format!("{key}: required string.")))
}

fn opt_string(body: &Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(bad_input(format!("{key}: must be a string."))),
    }
}

fn req_datetime(body: &Map<String, Value>, key: &str) -> Result<DateTime<FixedOffset>, ApiError> {
    let raw = req_string(body, key)?;
    pyjson::parse_datetime(&raw).map_err(|_| bad_input(format!("{key}: invalid RFC 3339 timestamp.")))
}

fn opt_datetime(body: &Map<String, Value>, key: &str) -> Result<Option<DateTime<FixedOffset>>, ApiError> {
    match opt_string(body, key)? {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Ok(None),
        Some(raw) => pyjson::parse_datetime(&raw)
            .map(Some)
            .map_err(|_| bad_input(format!("{key}: invalid RFC 3339 timestamp."))),
    }
}

fn opt_date(body: &Map<String, Value>, key: &str) -> Result<Option<NaiveDate>, ApiError> {
    match opt_string(body, key)? {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Ok(None),
        Some(raw) => NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
            .map(Some)
            .map_err(|_| bad_input(format!("{key}: invalid ISO date (YYYY-MM-DD)."))),
    }
}

fn opt_uuid(body: &Map<String, Value>, key: &str) -> Result<Option<Uuid>, ApiError> {
    match opt_string(body, key)? {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Ok(None),
        Some(raw) => Uuid::parse_str(raw.trim())
            .map(Some)
            .map_err(|_| bad_input(format!("{key}: must be a valid UUID."))),
    }
}

fn retract_reason(body: &Map<String, Value>) -> Result<String, ApiError> {
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_input("reason: required string."))?;
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return Err(bad_input("reason: must not be blank."));
    }
    if trimmed.chars().count() > cp::MAX_TEXT_LEN {
        return Err(bad_input(format!(
            "reason: must be at most {} characters.",
            cp::MAX_TEXT_LEN
        )));
    }
    Ok(trimmed.to_string())
}

fn correction_reason(body: &Map<String, Value>) -> Result<String, ApiError> {
    match body.get("reason") {
        None | Some(Value::Null) => Ok("corrected".into()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.chars().count() > cp::MAX_TEXT_LEN {
                return Err(bad_input(format!(
                    "reason: must be at most {} characters.",
                    cp::MAX_TEXT_LEN
                )));
            }
            if trimmed.is_empty() {
                Ok("corrected".into())
            } else {
                Ok(trimmed.to_string())
            }
        }
        Some(_) => Err(bad_input("reason: must be a string.")),
    }
}

fn correction_link(
    body: &Map<String, Value>,
    key: &str,
    include_sensitive: bool,
) -> Result<CarePlanCorrection, ApiError> {
    if !include_sensitive {
        // Decide from the caller's permission and request alone, without inspecting the old link.
        if body.contains_key("visit_id") || body.contains_key("course_id") {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "care_plan_link_read_only",
                LINK_READ_ONLY,
            ));
        }
        return Ok(CarePlanCorrection {
            include_sensitive,
            keep_link: true,
        });
    }

    let keep_link = match body.get("keep_link") {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) if !body.contains_key(key) => true,
        Some(Value::Bool(true)) => {
            return Err(bad_input(format!("keep_link: cannot also supply {key}.")));
        }
        Some(_) => return Err(bad_input("keep_link: must be a boolean.")),
    };
    Ok(CarePlanCorrection {
        include_sensitive,
        keep_link,
    })
}

fn parse_appointment(
    profile_id: Uuid,
    body: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
) -> Result<AppointmentIn, ApiError> {
    let appointment_status = match opt_string(body, "appointment_status")? {
        Some(s) => s,
        None => match opt_string(body, "status")? {
            Some(s) => s,
            None => "planned".into(),
        },
    };
    let input = AppointmentIn {
        profile_id,
        title: req_string(body, "title")?,
        starts_at: req_datetime(body, "starts_at")?,
        ends_at: opt_datetime(body, "ends_at")?,
        appointment_status,
        provider: opt_string(body, "provider")?,
        location: opt_string(body, "location")?,
        prep: opt_string(body, "prep")?,
        visit_id: opt_uuid(body, "visit_id")?,
        effective_at: opt_datetime(body, "effective_at")?,
        sensitivity: parse_sensitivity(body, previous)?,
    };
    input.validate()?;
    Ok(input)
}

fn parse_supplement_plan(
    profile_id: Uuid,
    body: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
) -> Result<SupplementPlanIn, ApiError> {
    let input = SupplementPlanIn {
        profile_id,
        name: req_string(body, "name")?,
        decision: req_string(body, "decision")?,
        dose_text: opt_string(body, "dose_text")?,
        schedule_text: opt_string(body, "schedule_text")?,
        reason_text: opt_string(body, "reason_text")?,
        starts_on: opt_date(body, "starts_on")?,
        ends_on: opt_date(body, "ends_on")?,
        course_id: opt_uuid(body, "course_id")?,
        effective_at: opt_datetime(body, "effective_at")?,
        sensitivity: parse_sensitivity(body, previous)?,
    };
    input.validate()?;
    Ok(input)
}

fn appointment_out(row: &Map<String, Value>, visible_visits: &HashSet<Uuid>) -> Value {
    let field = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
    let visit_id = row
        .get("visit_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|id| visible_visits.contains(id))
        .map(|id| Value::String(id.to_string()))
        .unwrap_or(Value::Null);
    let mut out = json!({
        "id": field("id"),
        "kind": "appointment",
        "title": field("title"),
        "starts_at": field("starts_at"),
        "ends_at": field("ends_at"),
        "appointment_status": field("appointment_status"),
        "provider": field("provider"),
        "location": field("location"),
        "prep": field("prep"),
        "visit_id": visit_id,
        "effective_at": field("effective_at"),
        "recorded_at": field("recorded_at"),
        "status": field("status"),
        "status_reason": field("status_reason"),
        "supersedes": field("supersedes"),
        "superseded_at": field("superseded_at"),
        "sensitivity": field("sensitivity"),
        "src": field("src_id"),
    });
    pydantic_datetimes(
        &mut out,
        &["starts_at", "ends_at", "effective_at", "recorded_at", "superseded_at"],
    );
    out
}

fn supplement_plan_out(row: &Map<String, Value>, visible_courses: &HashSet<Uuid>) -> Value {
    let field = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
    let course_id = row
        .get("course_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|id| visible_courses.contains(id))
        .map(|id| Value::String(id.to_string()))
        .unwrap_or(Value::Null);
    let mut out = json!({
        "id": field("id"),
        "kind": "supplement_plan",
        "name": field("name"),
        "decision": field("decision"),
        "dose_text": field("dose_text"),
        "schedule_text": field("schedule_text"),
        "reason_text": field("reason_text"),
        "starts_on": field("starts_on"),
        "ends_on": field("ends_on"),
        "course_id": course_id,
        "effective_at": field("effective_at"),
        "recorded_at": field("recorded_at"),
        "status": field("status"),
        "status_reason": field("status_reason"),
        "supersedes": field("supersedes"),
        "superseded_at": field("superseded_at"),
        "sensitivity": field("sensitivity"),
        "src": field("src_id"),
    });
    pydantic_datetimes(&mut out, &["effective_at", "recorded_at", "superseded_at"]);
    out
}

async fn appointments_out(
    conn: &mut PgConnection,
    perm: &Permission,
    rows: &mut [Map<String, Value>],
) -> Result<Vec<Value>, ApiError> {
    let visit_ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|r| r.get("visit_id").and_then(Value::as_str))
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();
    let readable: &[Uuid] = if perm.has("read:records") { &visit_ids } else { &[] };
    let visible =
        cp::visible_visit_ids(conn, perm.profile.id, readable, perm.may_read_sensitive("read:records")).await?;
    cp::redact_history_edges(conn, perm, cp::CarePlanKind::Appointment, rows).await?;
    Ok(rows.iter().map(|r| appointment_out(r, &visible)).collect())
}

async fn supplement_plans_out(
    conn: &mut PgConnection,
    perm: &Permission,
    rows: &mut [Map<String, Value>],
) -> Result<Vec<Value>, ApiError> {
    let course_ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|r| r.get("course_id").and_then(Value::as_str))
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();
    let readable: &[Uuid] = if perm.has("read:records") { &course_ids } else { &[] };
    let visible =
        cp::visible_course_ids(conn, perm.profile.id, readable, perm.may_read_sensitive("read:records")).await?;
    cp::redact_history_edges(conn, perm, cp::CarePlanKind::SupplementPlan, rows).await?;
    Ok(rows.iter().map(|r| supplement_plan_out(r, &visible)).collect())
}

// ------------------------------------------------------------- appointments --

async fn list_appointments(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
) -> Answer {
    let history = bool_param(&q, "history")?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    let view = if history {
        VersionView::All
    } else {
        VersionView::Current
    };
    let mut rows = cp::list_appointments(&mut tx, perm.profile.id, None, sensitive, view).await?;
    if history {
        rows.sort_by_key(|row| row["status"] != "current");
    }
    let ids: Vec<String> = rows.iter().map(id_of).collect();
    audit(&mut tx, &caller.0, &perm, "read", "appointment", &ids).await?;
    let items = appointments_out(&mut tx, &perm, &mut rows).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({ "items": items }))))
}

async fn read_appointment(State(rt): State<Runtime>, caller: Caller, Path((p, id)): Path<(String, String)>) -> Answer {
    let id = uuid_param("id", &id)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    let row = cp::get_appointment_for_profile(&mut tx, id, perm.profile.id, sensitive)
        .await?
        .ok_or_else(|| unknown("No such appointment."))?;
    if row["status"] == "provisional" {
        return Err(unknown("No such appointment."));
    }
    let mut items = appointments_out(&mut tx, &perm, &mut [row]).await?;
    audit(&mut tx, &caller.0, &perm, "read", "appointment", &[id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(items.pop().unwrap_or(Value::Null))))
}

async fn add_appointment(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let body = body_object(body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    reject_link_without_read(&body, &perm)?;
    let input = parse_appointment(perm.profile.id, &body, None)?;
    check_sensitivity(&input.sensitivity, &perm)?;
    let sensitive = perm.may_read_sensitive("read:records");
    let src = manual_src(&caller.0, perm.profile.id);
    let committed = cp::add_appointment(&mut tx, &input, &src, CarePlanOptions::new("person", sensitive)).await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "write",
        "appointment",
        &[committed.id.to_string()],
    )
    .await?;
    let row = cp::get_appointment(&mut tx, committed.id)
        .await?
        .ok_or_else(|| unknown("No such appointment."))?;
    let mut out = appointments_out(&mut tx, &perm, &mut [row]).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(out.pop().unwrap_or(Value::Null))))
}

async fn correct_appointment(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let id = uuid_param("id", &id)?;
    let body = body_object(body)?;
    let reason = correction_reason(&body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    let previous = cp::get_appointment_for_profile(&mut tx, id, perm.profile.id, sensitive)
        .await?
        .ok_or_else(|| unknown("No such appointment."))?;
    let correction = correction_link(&body, "visit_id", sensitive)?;
    let input = parse_appointment(perm.profile.id, &body, Some(&previous))?;
    check_sensitivity(&input.sensitivity, &perm)?;
    let src = manual_src(&caller.0, perm.profile.id);
    let committed = cp::supersede_appointment(&mut tx, id, &input, &src, "person", &reason, correction).await?;
    let ids = [id.to_string(), committed.id.to_string()];
    audit(&mut tx, &caller.0, &perm, "correct", "appointment", &ids).await?;
    let row = cp::get_appointment(&mut tx, committed.id)
        .await?
        .ok_or_else(|| unknown("No such appointment."))?;
    let mut out = appointments_out(&mut tx, &perm, &mut [row]).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(out.pop().unwrap_or(Value::Null))))
}

async fn retract_appointment(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let id = uuid_param("id", &id)?;
    let reason = retract_reason(&body_object(body)?)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    cp::get_appointment_for_profile(&mut tx, id, perm.profile.id, sensitive)
        .await?
        .ok_or_else(|| unknown("No such appointment."))?;
    cp::retract_appointment(&mut tx, id, &reason).await?;
    audit(&mut tx, &caller.0, &perm, "retract", "appointment", &[id.to_string()]).await?;
    let row = cp::get_appointment(&mut tx, id)
        .await?
        .ok_or_else(|| unknown("No such appointment."))?;
    let mut out = appointments_out(&mut tx, &perm, &mut [row]).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(out.pop().unwrap_or(Value::Null))))
}

// -------------------------------------------------------- supplement plans --

async fn list_supplement_plans(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
) -> Answer {
    let history = bool_param(&q, "history")?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    let view = if history {
        VersionView::All
    } else {
        VersionView::Current
    };
    let mut rows = cp::list_supplement_plans(&mut tx, perm.profile.id, None, sensitive, view).await?;
    if history {
        rows.sort_by_key(|row| row["status"] != "current");
    }
    let ids: Vec<String> = rows.iter().map(id_of).collect();
    audit(&mut tx, &caller.0, &perm, "read", "supplement_plan", &ids).await?;
    let items = supplement_plans_out(&mut tx, &perm, &mut rows).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({ "items": items }))))
}

async fn read_supplement_plan(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
) -> Answer {
    let id = uuid_param("id", &id)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    let row = cp::get_supplement_plan_for_profile(&mut tx, id, perm.profile.id, sensitive)
        .await?
        .ok_or_else(|| unknown("No such supplement plan."))?;
    if row["status"] == "provisional" {
        return Err(unknown("No such supplement plan."));
    }
    let mut items = supplement_plans_out(&mut tx, &perm, &mut [row]).await?;
    audit(&mut tx, &caller.0, &perm, "read", "supplement_plan", &[id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(items.pop().unwrap_or(Value::Null))))
}

async fn add_supplement_plan(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let body = body_object(body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    reject_link_without_read(&body, &perm)?;
    let input = parse_supplement_plan(perm.profile.id, &body, None)?;
    check_sensitivity(&input.sensitivity, &perm)?;
    let sensitive = perm.may_read_sensitive("read:records");
    let src = manual_src(&caller.0, perm.profile.id);
    let committed = cp::add_supplement_plan(&mut tx, &input, &src, CarePlanOptions::new("person", sensitive)).await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "write",
        "supplement_plan",
        &[committed.id.to_string()],
    )
    .await?;
    let row = cp::get_supplement_plan(&mut tx, committed.id)
        .await?
        .ok_or_else(|| unknown("No such supplement plan."))?;
    let mut out = supplement_plans_out(&mut tx, &perm, &mut [row]).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(out.pop().unwrap_or(Value::Null))))
}

async fn correct_supplement_plan(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let id = uuid_param("id", &id)?;
    let body = body_object(body)?;
    let reason = correction_reason(&body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    let previous = cp::get_supplement_plan_for_profile(&mut tx, id, perm.profile.id, sensitive)
        .await?
        .ok_or_else(|| unknown("No such supplement plan."))?;
    let correction = correction_link(&body, "course_id", sensitive)?;
    let input = parse_supplement_plan(perm.profile.id, &body, Some(&previous))?;
    check_sensitivity(&input.sensitivity, &perm)?;
    let src = manual_src(&caller.0, perm.profile.id);
    let committed = cp::supersede_supplement_plan(&mut tx, id, &input, &src, "person", &reason, correction).await?;
    let ids = [id.to_string(), committed.id.to_string()];
    audit(&mut tx, &caller.0, &perm, "correct", "supplement_plan", &ids).await?;
    let row = cp::get_supplement_plan(&mut tx, committed.id)
        .await?
        .ok_or_else(|| unknown("No such supplement plan."))?;
    let mut out = supplement_plans_out(&mut tx, &perm, &mut [row]).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(out.pop().unwrap_or(Value::Null))))
}

async fn retract_supplement_plan(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let id = uuid_param("id", &id)?;
    let reason = retract_reason(&body_object(body)?)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    cp::get_supplement_plan_for_profile(&mut tx, id, perm.profile.id, sensitive)
        .await?
        .ok_or_else(|| unknown("No such supplement plan."))?;
    cp::retract_supplement_plan(&mut tx, id, &reason).await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "retract",
        "supplement_plan",
        &[id.to_string()],
    )
    .await?;
    let row = cp::get_supplement_plan(&mut tx, id)
        .await?
        .ok_or_else(|| unknown("No such supplement plan."))?;
    let mut out = supplement_plans_out(&mut tx, &perm, &mut [row]).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(out.pop().unwrap_or(Value::Null))))
}
