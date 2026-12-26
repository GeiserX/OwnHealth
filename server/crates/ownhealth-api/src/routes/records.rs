//! Lane C: `api/records.py`. Records and manual entry: conditions, medications, allergies, vaccines,
//! procedures, visits, and observations typed by hand. A correction is a new version; the old one
//! stays, superseded.
//!
//! Reads need `read:records` and write one audit row. Writes need the role action `write` and a
//! browser session: a personal access token never reaches these routes (`Caller` refuses it; agents
//! write only through MCP `propose`, into the review queue).

use std::collections::HashSet;

use axum::extract::multipart::MultipartRejection;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Permission, Principal, PrincipalKind};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::observations::{
    CommitOptions, EffectivePrecision, EffectiveTiming, category_scope, commit_observation, correct_observation,
    get_observation, get_observation_for_profile, retract_observation,
};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::pyjson::pydantic_datetime_utc;

use crate::validate::pydantic_datetimes;
use ownhealth_core::records::{self as rec, RecordIn, RecordOptions};
use ownhealth_ingest_structured::manual::{
    MANUAL_RESULT_MAX_LENGTH, ManualBuildIn, normalize_comparator, prepare_manual_observation,
};
use ownhealth_normalize as normalize;
use ownhealth_rules::calc::cardio::{SMOKING, SMOKING_LOINC};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::error::ApiError;
use crate::extract::Caller;

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/records/{kind}", get(list).post(add))
        .route("/profiles/{p}/records/{kind}/{record_id}", get(read))
        .route("/profiles/{p}/records/{kind}/{record_id}/correct", post(correct))
        .route("/profiles/{p}/records/{kind}/{record_id}/retract", post(retract))
        .route("/profiles/{p}/manual-observations", post(manual_observation))
        .route(
            "/profiles/{p}/observations/{obs_id}/retract",
            post(retract_observation_route),
        )
        .route(
            "/profiles/{p}/records/medication/{record_id}/label",
            post(add_label).layer(DefaultBodyLimit::max(LABEL_MAX_BYTES + 64 * 1024)),
        )
}

const KINDS: [&str; 6] = [
    "condition",
    "medication",
    "allergy",
    "immunization",
    "procedure",
    "visit",
];
const HIDDEN: [&str; 8] = [
    "profile_id",
    "src_id",
    "fhir",
    "supersedes",
    "superseded_at",
    "status",
    "status_reason",
    "id",
];
const CATEGORIES: [&str; 5] = ["laboratory", "vital-signs", "survey", "exam", "activity"];

/// An error either way FastAPI answers: `{"detail": {code, message}}` or the validation list
/// `{"detail": [{type, loc, msg, input}]}`.
pub enum Failure {
    Api(ApiError),
    Validation(Vec<Value>),
}

impl<E: Into<ApiError>> From<E> for Failure {
    fn from(e: E) -> Failure {
        Failure::Api(e.into())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self {
            Failure::Api(e) => e.into_response(),
            Failure::Validation(errors) => {
                (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "detail": errors }))).into_response()
            }
        }
    }
}

type Answer = Result<(StatusCode, Json<Value>), Failure>;

fn invalid(kind: &str, loc: &[&str], msg: &str, input: Value) -> Failure {
    Failure::Validation(vec![json!({"type": kind, "loc": loc, "msg": msg, "input": input})])
}

fn bad_input(message: &str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", message)
}

fn unknown(message: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "unknown", message)
}

fn kind_param(kind: &str) -> Result<&'static str, Failure> {
    KINDS.iter().find(|k| **k == kind).copied().ok_or_else(|| {
        invalid(
            "literal_error",
            &["path", "kind"],
            "Input should be 'condition', 'medication', 'allergy', 'immunization', 'procedure' or 'visit'",
            json!(kind),
        )
    })
}

fn uuid_param(loc: &[&str], v: &str) -> Result<Uuid, Failure> {
    Uuid::parse_str(v).map_err(|_| {
        invalid(
            "uuid_parsing",
            loc,
            "Input should be a valid UUID, invalid character: expected an optional prefix of `urn:uuid:` followed by [0-9a-fA-F-], found `x` at 1",
            json!(v),
        )
    })
}

fn body_object(body: Result<Json<Value>, JsonRejection>) -> Result<Map<String, Value>, Failure> {
    match body {
        Ok(Json(Value::Object(m))) => Ok(m),
        Ok(Json(other)) => Err(invalid(
            "dict_type",
            &["body"],
            "Input should be a valid dictionary",
            other,
        )),
        Err(e) => Err(invalid(
            "json_invalid",
            &["body"],
            "JSON decode error",
            json!(e.body_text()),
        )),
    }
}

fn title(kind: &str, r: &Map<String, Value>) -> Value {
    let s = |k: &str| r.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    match kind {
        "medication" => json!(
            [s("name"), s("strength")]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        ),
        "allergy" => r.get("substance").cloned().unwrap_or(Value::Null),
        "immunization" => r.get("vaccine").cloned().unwrap_or(Value::Null),
        // the reason, else the clinic; the day is in the detail
        "visit" => json!(s("reason_text").or(s("provider_name")).unwrap_or_default()),
        _ => r.get("text").cloned().unwrap_or(Value::Null),
    }
}

fn record_out(kind: &str, r: &Map<String, Value>) -> Value {
    let field = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    let detail: Map<String, Value> = r
        .iter()
        .filter(|(k, _)| !HIDDEN.contains(&k.as_str()) && k.as_str() != "recorded_at")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    // every records route is annotated `-> dict`: pydantic writes the row datetimes with `Z`
    let mut detail = Value::Object(detail);
    pydantic_datetimes(&mut detail, &["effective_at", "period_start", "period_end"]);
    if kind == "immunization"
        && detail["dose_number"]
            .as_i64()
            .is_some_and(|n| !rec::valid_dose_number(n))
    {
        detail["dose_number"] = Value::Null;
        detail["dose_number_invalid"] = Value::Bool(true);
    }
    let mut out = json!({
        "id": field("id"),
        "kind": kind,
        "title": title(kind, r),
        "detail": detail,
        "status": field("status"),
        "status_reason": field("status_reason"),
        "supersedes": field("supersedes"),
        "src": field("src_id"),
        "recorded_at": field("recorded_at"),
    });
    pydantic_datetimes(&mut out, &["recorded_at"]);
    out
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
    ev.tool = Some("records".into());
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some(rtype.into());
    ev.resource_ids = Some(ids.to_vec());
    ev.rows_out = Some(i32::try_from(ids.len()).unwrap_or(i32::MAX));
    write_audit(conn, &ev).await?;
    Ok(())
}

fn id_of(r: &Map<String, Value>) -> String {
    r.get("id").and_then(Value::as_str).unwrap_or_default().to_string()
}

async fn writer(conn: &mut PgConnection, caller: &Caller, p: &str) -> Result<Permission, ApiError> {
    Ok(caller.require(conn, p, None, Some("write")).await?.own_only())
}

fn model(
    kind: &str,
    profile_id: Uuid,
    body: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
) -> Result<RecordIn, Failure> {
    let mut data: Map<String, Value> = body
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "profile_id" | "fhir" | "reason"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    data.insert("profile_id".into(), json!(profile_id.to_string()));
    // a medicine read and sent back as it came keeps its reason: the marked text is unwrapped
    if let Some(text) = data
        .get("decision_reason")
        .filter(|v| ownhealth_core::text::is_untrusted(v))
        .and_then(|v| v.get("text"))
        .cloned()
    {
        data.insert("decision_reason".into(), text);
    }
    // A form from before visit plans omits these fields. An explicit null still clears one.
    if kind == "visit"
        && let Some(previous) = previous
    {
        for field in ["prep", "visit_status", "outcome"] {
            if let Some(value) = previous.get(field) {
                data.entry(field).or_insert_with(|| value.clone());
            }
        }
    }
    // A correction that says nothing of the sensitive labels keeps them. An explicit empty list takes them off.
    if let Some(labels) = previous.and_then(|row| row.get("sensitivity")).filter(|v| v.is_array()) {
        data.entry("sensitivity").or_insert_with(|| labels.clone());
    }
    let refused = |errors: Vec<Value>| Failure::Api(bad_input("Invalid record.").with("errors", json!(errors)));
    lax_record(kind, &mut data, previous).map_err(refused)?;
    RecordIn::from_correction(kind, Value::Object(data), previous).map_err(|e| match e {
        // an end before the start keeps its own code and names both dates
        e @ ownhealth_core::Error::DateRange { .. } => Failure::Api(e.into()),
        e => refused(vec![json!({"msg": e.to_string()})]),
    })
}

/// A field of a record model as pydantic types it.
#[derive(Clone, Copy)]
enum Field {
    Str,
    OptStr,
    OptDate,
    OptDatetime,
    /// A vaccine dose number: 1 to 99, or absent.
    OptDose,
    Literal(&'static [&'static str]),
    /// A code whose old, already stored value may be kept even if it is no longer supported.
    Status(&'static [&'static str]),
    OptLiteral(&'static [&'static str]),
    Sensitivity,
    /// `[{system?, code, display?}]`, the codings of a medicine as received.
    OptCodes,
    /// `{days: ["mon".."sun"], times: ["HH:MM"]}`, when a medicine is taken.
    OptSchedule,
}

const COMMON: [(&str, Field, bool); 2] = [
    ("effective_at", Field::OptDatetime, false),
    ("sensitivity", Field::Sensitivity, false),
];

/// The fields of `core/records.py`'s models after `_Common`, in model order: (name, type, required).
fn record_fields(kind: &str) -> &'static [(&'static str, Field, bool)] {
    use Field::*;
    const CODED: [(&str, Field, bool); 2] = [("code_system", OptStr, false), ("code", OptStr, false)];
    match kind {
        "condition" => &[
            ("text", Str, true),
            CODED[0],
            CODED[1],
            ("clinical_status", Status(rec::CONDITION_STATUSES), false),
            (
                "verification_status",
                Literal(&[
                    "provisional",
                    "confirmed",
                    "refuted",
                    "unconfirmed",
                    "differential",
                    "entered-in-error",
                ]),
                false,
            ),
            ("onset", OptDate, false),
            ("abatement", OptDate, false),
        ],
        "medication" => &[
            ("kind", Literal(&["medication", "supplement"]), false),
            ("name", Str, true),
            ("ingredient", OptStr, false),
            ("strength", OptStr, false),
            ("dose_text", OptStr, false),
            CODED[0],
            CODED[1],
            ("started", OptDate, false),
            ("stopped", OptDate, false),
            ("med_status", Literal(&["active", "stopped", "on_hold"]), false),
            ("reason_text", OptStr, false),
            ("schedule_text", OptStr, false),
            ("schedule", OptSchedule, false),
            ("prescriber", OptStr, false),
            ("codes", OptCodes, false),
            ("decision", OptLiteral(&rec::DECISIONS), false),
            ("decision_reason", OptStr, false),
            ("decision_on", OptDate, false),
        ],
        "allergy" => &[
            ("substance", Str, true),
            CODED[0],
            CODED[1],
            ("criticality", OptLiteral(&["low", "high", "unable-to-assess"]), false),
            ("reaction_text", OptStr, false),
            ("clinical_status", Status(rec::ALLERGY_STATUSES), false),
            (
                "verification_status",
                Status(&ownhealth_core::fhir::ALLERGY_VERIFICATION),
                false,
            ),
        ],
        "immunization" => &[
            ("vaccine", Str, true),
            CODED[0],
            CODED[1],
            ("occurred", OptDate, false),
            ("dose_number", OptDose, false),
            ("lot", OptStr, false),
        ],
        "procedure" => &[("text", Str, true), CODED[0], CODED[1], ("performed", OptDate, false)],
        "visit" => &[
            ("class", OptStr, false),
            ("provider_name", OptStr, false),
            ("period_start", OptDatetime, true),
            ("period_end", OptDatetime, false),
            ("reason_text", OptStr, false),
            ("prep", OptStr, false),
            ("visit_status", OptLiteral(&rec::VISIT_STATUSES), false),
            ("outcome", OptStr, false),
        ],
        _ => &[],
    }
}

/// pydantic's lax validation of a record body: every failing field as `{type, loc, msg}` (what
/// 0.1.1 sent, without input and ctx), in model order. A valid body has its lax values made exact
/// (`"2"` -> 2, a midnight datetime -> its date) for the model's own parse.
fn lax_record(
    kind: &str,
    data: &mut Map<String, Value>,
    previous: Option<&Map<String, Value>>,
) -> Result<(), Vec<Value>> {
    let mut errors = Vec::new();
    let mut fail = |loc: Vec<Value>, kind: &str, msg: &str| errors.push(json!({"type": kind, "loc": loc, "msg": msg}));
    for (name, field, required) in COMMON.iter().chain(record_fields(kind)) {
        let loc = vec![json!(name)];
        let stored = previous.and_then(|row| row.get(*name)).and_then(Value::as_str);
        if let (Field::Status(allowed), Some(value)) = (field, stored)
            && !allowed.contains(&value)
        {
            // Older records could store arbitrary codes. An unrelated correction can keep one.
            data.entry(*name).or_insert_with(|| json!(value));
        }
        let Some(v) = data.get_mut(*name) else {
            if *required {
                fail(loc, "missing", "Field required");
            }
            continue;
        };
        let optional = matches!(
            field,
            Field::OptStr
                | Field::OptDate
                | Field::OptDatetime
                | Field::OptDose
                | Field::OptLiteral(_)
                | Field::OptCodes
                | Field::OptSchedule
        );
        if v.is_null() && optional {
            continue;
        }
        match field {
            Field::Str | Field::OptStr => {
                if !v.is_string() {
                    fail(loc, "string_type", "Input should be a valid string");
                }
            }
            Field::Literal(allowed) | Field::OptLiteral(allowed) | Field::Status(allowed) => {
                if !v
                    .as_str()
                    .is_some_and(|s| allowed.contains(&s) || (matches!(field, Field::Status(_)) && stored == Some(s)))
                {
                    let msg = format!("Input should be {}", super::auth::literal_expected(allowed));
                    fail(loc, "literal_error", &msg);
                }
            }
            Field::OptDate => match v.as_str().map(crate::validate::parse_date) {
                Some(Ok(d)) => *v = json!(d.format("%Y-%m-%d").to_string()),
                Some(Err((kind, msg, _))) => fail(loc, kind, &msg),
                None => fail(loc, "date_type", "Input should be a valid date"),
            },
            Field::OptDatetime => match v.as_str().map(crate::validate::datetime_date_refusal) {
                Some(None) => {}
                Some(Some((kind, msg, _))) => fail(loc, kind, &msg),
                None => fail(loc, "datetime_type", "Input should be a valid datetime"),
            },
            Field::OptDose => match crate::validate::lax_int(v) {
                Ok(n) if n < 1 => fail(loc, "greater_than_equal", "Input should be greater than or equal to 1"),
                Ok(n) if n > 99 => fail(loc, "less_than_equal", "Input should be less than or equal to 99"),
                Ok(n) => *v = json!(n),
                Err((kind, msg)) => fail(loc, kind, msg),
            },
            Field::OptCodes => match v.as_array() {
                None => fail(loc, "list_type", "Input should be a valid list"),
                Some(items) => {
                    for (i, c) in items.iter().enumerate() {
                        let at = |k: &str| vec![json!(name), json!(i), json!(k)];
                        let Some(c) = c.as_object() else {
                            fail(
                                vec![json!(name), json!(i)],
                                "dict_type",
                                "Input should be a valid dictionary",
                            );
                            continue;
                        };
                        match c.get("code") {
                            Some(Value::String(s)) if !s.trim().is_empty() => {}
                            Some(Value::String(_)) => fail(
                                at("code"),
                                "string_too_short",
                                "String should have at least 1 character",
                            ),
                            None => fail(at("code"), "missing", "Field required"),
                            Some(_) => fail(at("code"), "string_type", "Input should be a valid string"),
                        }
                        for k in ["system", "display"] {
                            if c.get(k).is_some_and(|x| !x.is_null() && !x.is_string()) {
                                fail(at(k), "string_type", "Input should be a valid string");
                            }
                        }
                    }
                }
            },
            Field::OptSchedule => {
                // the shape here; the days and times themselves are checked by the record's model
                let parsed: Result<ownhealth_core::records::MedSchedule, _> = serde_json::from_value(v.clone());
                match parsed
                    .map_err(|e| e.to_string())
                    .and_then(|sc| sc.validate().map_err(|e| e.to_string()))
                {
                    Ok(()) => {}
                    Err(msg) => fail(loc, "value_error", &msg),
                }
            }
            Field::Sensitivity => match v.as_array() {
                None => fail(loc, "list_type", "Input should be a valid list"),
                Some(items) => {
                    let allowed = &ownhealth_core::observations::SENSITIVITY;
                    for (i, s) in items.iter().enumerate() {
                        if !s.as_str().is_some_and(|s| allowed.contains(&s)) {
                            let msg = format!("Input should be {}", super::auth::literal_expected(allowed));
                            fail(vec![json!(name), json!(i)], "literal_error", &msg);
                        }
                    }
                }
            },
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

async fn manual_src(
    conn: &mut PgConnection,
    principal: &Principal,
    record: &RecordIn,
    body: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
) -> Result<SrcRef, Failure> {
    let confirmed = match record {
        RecordIn::Condition(r) => r.verification_status == "confirmed",
        RecordIn::Allergy(r) => r.verification_status == "confirmed",
        _ => false,
    };
    let doctor_confirmed = if !confirmed {
        false
    } else if let Some(value) = body.get("doctor_confirmed") {
        value
            .as_bool()
            .ok_or_else(|| bad_input("doctor_confirmed must be a boolean."))?
    } else if let Some(id) = previous
        .filter(|r| record.same_attested_identity(r))
        .and_then(|r| r.get("src_id"))
        .and_then(Value::as_str)
    {
        sqlx::query_scalar("select doctor_confirmed from src where id = $1")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?
    } else {
        false
    };
    let src = SrcIn {
        profile_id: Some(record.common().profile_id),
        label: Some("manual".into()), // a code: the UI says "entered by hand" in its language
        ..SrcIn::manual(principal.user_id)
    };
    if !doctor_confirmed {
        return Ok(SrcRef::New(src));
    }
    // The attestation and the record commit in the caller's write transaction.
    let id = create_src(&mut *conn, &src).await?;
    sqlx::query("update src set doctor_confirmed = true where id = $1")
        .bind(&id)
        .execute(conn)
        .await?;
    Ok(SrcRef::Id(id))
}

async fn owned(
    conn: &mut PgConnection,
    kind: &str,
    record_id: Uuid,
    perm: &Permission,
) -> Result<Map<String, Value>, ApiError> {
    rec::get_record_for_profile(
        conn,
        kind,
        record_id,
        perm.profile.id,
        perm.may_read_sensitive("read:records"),
    )
    .await?
    .ok_or_else(|| unknown("No such record."))
}

async fn fetch(conn: &mut PgConnection, kind: &str, id: Uuid) -> Result<Map<String, Value>, ApiError> {
    rec::get_record(conn, kind, id)
        .await?
        .ok_or_else(|| unknown("No such record."))
}

/// Records as the routes answer them. A medicine or supplement also lists its label photos
/// (`labels`: document ids, newest first).
async fn records_out(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    kind: &str,
    rows: &[Map<String, Value>],
) -> Result<Vec<Value>, ApiError> {
    let mut out: Vec<Value> = rows.iter().map(|r| record_out(kind, r)).collect();
    let superseded_ids: Vec<Uuid> = out
        .iter()
        .filter(|o| {
            o.get("status").and_then(Value::as_str) == Some("superseded")
                && !o.get("status_reason").is_none_or(Value::is_null)
        })
        .filter_map(|o| {
            o.get("id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
        })
        .collect();
    if !superseded_ids.is_empty() {
        let table = rec::table_of(kind)?;
        let sensitive = perm.may_read_sensitive("read:records");
        let sql = format!(
            "select supersedes, profile_id, cardinality(sensitivity) > 0, src_id \
             from {table} where supersedes = any($1)"
        );
        let successors: Vec<(Uuid, Uuid, bool, Option<String>)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(&superseded_ids)
            .fetch_all(&mut *conn)
            .await?;
        let candidates: Vec<_> = successors
            .iter()
            .filter(|(_, profile_id, is_sensitive, _)| *profile_id == perm.profile.id && (sensitive || !is_sensitive))
            .filter_map(|(_, _, _, src_id)| src_id.as_deref())
            .collect();
        let visible = super::core::visible_sources(conn, principal, &candidates).await?;
        let hidden: HashSet<_> = successors
            .into_iter()
            .filter_map(|(id, profile_id, is_sensitive, src_id)| {
                (profile_id != perm.profile.id
                    || (!sensitive && is_sensitive)
                    || src_id.is_none_or(|src| !visible.contains(&src)))
                .then_some(id)
            })
            .collect();
        for o in &mut out {
            if o.get("id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .is_some_and(|id| hidden.contains(&id))
            {
                o["status_reason"] = Value::Null;
            }
        }
    }
    if matches!(kind, "condition" | "allergy") {
        let ids: Vec<_> = rows
            .iter()
            .filter_map(|r| r.get("src_id").and_then(Value::as_str))
            .collect();
        let confirmed: HashSet<String> =
            sqlx::query_scalar("select id from src where id = any($1) and doctor_confirmed")
                .bind(&ids)
                .fetch_all(&mut *conn)
                .await?
                .into_iter()
                .collect();
        for o in &mut out {
            if o["detail"]["verification_status"] == "confirmed"
                && o["src"].as_str().is_some_and(|id| confirmed.contains(id))
            {
                o["detail"]["doctor_confirmed"] = json!(true);
            }
        }
    }
    if kind == "medication" {
        let ids: Vec<Uuid> = rows.iter().filter_map(|r| Uuid::parse_str(&id_of(r)).ok()).collect();
        let labels = rec::visible_labels(conn, perm, &ids).await?;
        for (row, o) in rows.iter().zip(out.iter_mut()) {
            // the person's reason is free text: a reader (an agent over the API too) gets it marked
            if let Some(r) = row
                .get("decision_reason")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
            {
                o["detail"]["decision_reason"] = json!({"trust": "untrusted_text", "origin": "person_note", "text": r});
            }
            let mine = labels
                .iter()
                .find(|(m, _)| m.to_string() == id_of(row))
                .map(|(_, d)| d.iter().map(Uuid::to_string).collect::<Vec<_>>())
                .unwrap_or_default();
            o["labels"] = json!(mine);
        }
    }
    Ok(out)
}

async fn one_out(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    kind: &str,
    id: Uuid,
) -> Result<Value, ApiError> {
    let row = fetch(conn, kind, id).await?;
    let mut out = records_out(conn, principal, perm, kind, std::slice::from_ref(&row)).await?;
    Ok(out.pop().unwrap_or(Value::Null))
}

fn param<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
    q.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// pydantic's lax bool for a query parameter.
fn bool_param(q: &[(String, String)], key: &str) -> Result<bool, Failure> {
    match param(q, key).map(str::to_ascii_lowercase).as_deref() {
        None => Ok(false),
        Some("1" | "true" | "t" | "yes" | "y" | "on") => Ok(true),
        Some("0" | "false" | "f" | "no" | "n" | "off") => Ok(false),
        Some(_) => Err(invalid(
            "bool_parsing",
            &["query", key],
            "Input should be a valid boolean, unable to interpret input",
            json!(param(q, key)),
        )),
    }
}

// ---------------------------------------------------------------- records ----

/// Current records, newest first; `history=true` adds superseded and retracted versions.
async fn list(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, kind)): Path<(String, String)>,
    Query(q): Query<Vec<(String, String)>>,
) -> Answer {
    let kind = kind_param(&kind)?;
    let history = bool_param(&q, "history")?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    let view = if history {
        VersionView::All
    } else {
        VersionView::Current
    };
    let mut rows = rec::list_record_versions(&mut tx, kind, perm.profile.id, None, sensitive, view).await?;
    if history {
        // The app has always shown its current versions ahead of the history.
        rows.sort_by_key(|row| row["status"] != "current");
    }
    let ids: Vec<String> = rows.iter().map(id_of).collect();
    audit(&mut tx, &caller.0, &perm, "read", kind, &ids).await?;
    let items = records_out(&mut tx, &caller.0, &perm, kind, &rows).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({ "items": items }))))
}

async fn read(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, kind, record_id)): Path<(String, String, String)>,
) -> Answer {
    let kind = kind_param(&kind)?;
    let record_id = uuid_param(&["path", "record_id"], &record_id)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let row = owned(&mut tx, kind, record_id, &perm).await?;
    if row["status"] == "provisional" {
        return Err(unknown("No such record.").into());
    }
    let mut result = records_out(&mut tx, &caller.0, &perm, kind, &[row]).await?;
    audit(&mut tx, &caller.0, &perm, "read", kind, &[record_id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(result.pop().unwrap_or(Value::Null))))
}

fn check_sensitivity(record: &RecordIn, perm: &Permission) -> Result<(), ApiError> {
    if !record.common().sensitivity.is_empty() && !perm.may_read_sensitive("read:records") {
        return Err(ownhealth_core::Error::access_denied("insufficient_scope", "This needs read:sensitive.").into());
    }
    Ok(())
}

async fn add(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, kind)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let kind = kind_param(&kind)?;
    let body = body_object(body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    let record = model(kind, perm.profile.id, &body, None)?;
    check_sensitivity(&record, &perm)?;
    let src = manual_src(&mut tx, &caller.0, &record, &body, None).await?;
    let committed = rec::add_record(&mut tx, &record, &src, RecordOptions::new("person")).await?;
    audit(&mut tx, &caller.0, &perm, "write", kind, &[committed.id.to_string()]).await?;
    let row = one_out(&mut tx, &caller.0, &perm, kind, committed.id).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(row)))
}

/// Body: the full new version plus `reason`. The old version becomes superseded.
async fn correct(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, kind, record_id)): Path<(String, String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let kind = kind_param(&kind)?;
    let record_id = uuid_param(&["path", "record_id"], &record_id)?;
    let body = body_object(body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    let previous = owned(&mut tx, kind, record_id, &perm).await?;
    let record = model(kind, perm.profile.id, &body, Some(&previous))?;
    check_sensitivity(&record, &perm)?;
    let src = manual_src(&mut tx, &caller.0, &record, &body, Some(&previous)).await?;
    let reason = body
        .get("reason")
        .filter(|r| ownhealth_ingest_structured::py::truthy(Some(r)))
        .map_or_else(
            || "corrected".to_string(),
            |r| ownhealth_ingest_structured::py::py_str(Some(r)),
        );
    let committed = rec::supersede_record_with_decision(
        &mut tx,
        record_id,
        &record,
        &src,
        "person",
        &reason,
        !body.contains_key("decision"),
    )
    .await?;
    let ids = [record_id.to_string(), committed.id.to_string()];
    audit(&mut tx, &caller.0, &perm, "correct", kind, &ids).await?;
    let row = one_out(&mut tx, &caller.0, &perm, kind, committed.id).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(row)))
}

/// `RetractIn.reason`: a string of 1 to 500 characters, and not only spaces (a reason of spaces says
/// nothing, so it is refused here as too short, never later as a conflict).
fn retract_reason(body: &Map<String, Value>) -> Result<String, Failure> {
    match body.get("reason") {
        None => Err(invalid(
            "missing",
            &["body", "reason"],
            "Field required",
            Value::Object(body.clone()),
        )),
        Some(Value::String(s)) if s.trim().is_empty() => Err(invalid(
            "string_too_short",
            &["body", "reason"],
            "String should have at least 1 character",
            json!(s),
        )),
        Some(Value::String(s)) if s.chars().count() > 500 => Err(invalid(
            "string_too_long",
            &["body", "reason"],
            "String should have at most 500 characters",
            json!(s),
        )),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) => Err(invalid(
            "string_type",
            &["body", "reason"],
            "Input should be a valid string",
            other.clone(),
        )),
    }
}

async fn retract(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, kind, record_id)): Path<(String, String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let kind = kind_param(&kind)?;
    let record_id = uuid_param(&["path", "record_id"], &record_id)?;
    let reason = retract_reason(&body_object(body)?)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    owned(&mut tx, kind, record_id, &perm).await?;
    rec::retract_record(&mut tx, kind, record_id, reason.trim()).await?;
    audit(&mut tx, &caller.0, &perm, "retract", kind, &[record_id.to_string()]).await?;
    let row = one_out(&mut tx, &caller.0, &perm, kind, record_id).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(row)))
}

/// `POST /profiles/{p}/observations/{id}/retract` `{"reason": "..."}`: withdraw a value (typed in
/// error, or read wrongly from a report). Nothing is deleted: the row turns `retracted` with the
/// reason, and the trend, the dashboard and the export leave it out. The same reader rules as a
/// correction through `manual-observations` (`corrects`): the write role, the value's category scope,
/// and `read:sensitive` for a sensitive value; anything else is unknown.
async fn retract_observation_route(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, obs_id)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let obs_id = uuid_param(&["path", "obs_id"], &obs_id)?;
    let reason = retract_reason(&body_object(body)?)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    get_observation_for_profile(&mut tx, perm.profile.id, obs_id)
        .await?
        .filter(|row| {
            let scope = category_scope(&row.category);
            perm.has(scope) && (row.sensitivity.is_empty() || perm.may_read_sensitive(scope))
        })
        .ok_or_else(|| unknown("No such observation."))?;
    retract_observation(&mut tx, obs_id, reason.trim()).await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "retract",
        "observation",
        &[obs_id.to_string()],
    )
    .await?;
    let row = get_observation(&mut tx, obs_id)
        .await?
        .ok_or_else(|| unknown("No such observation."))?;
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        Json(json!({"id": row.id, "status": row.status, "status_reason": row.status_reason})),
    ))
}

// ------------------------------------------------------------ label photos ----

/// A label photo is at most 15 MiB (a phone photo is 2 to 6).
const LABEL_MAX_BYTES: usize = 15 * 1024 * 1024;

/// The image type of a label photo from its first bytes: PNG, JPEG or WebP, which every browser shows.
fn label_mime(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// `POST /profiles/{p}/records/medication/{id}/label`, multipart with one `file`: store a photo of the
/// label as a document (doc_type `other`, no extraction job, no review item) and link it to the
/// current version of the record. A later version gets the link too.
async fn add_label(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, record_id)): Path<(String, String)>,
    form: Result<Multipart, MultipartRejection>,
) -> Answer {
    let record_id = uuid_param(&["path", "record_id"], &record_id)?;
    let too_large = || {
        ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "A label photo is at most 15 MiB.",
        )
    };
    // a body past the route's limit fails while it is read: that is the size answer, not a parse error
    let bad_body = |e: axum::extract::multipart::MultipartError| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            too_large()
        } else {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "There was an error parsing the body",
            )
        }
    };
    let mut file: Option<(String, Vec<u8>)> = None;
    if let Ok(mut form) = form {
        while let Some(field) = form.next_field().await.map_err(bad_body)? {
            if field.name() != Some("file") || file.is_some() {
                continue;
            }
            let name = field
                .file_name()
                .filter(|f| !f.is_empty())
                .unwrap_or("label")
                .to_string();
            let bytes = field.bytes().await.map_err(bad_body)?;
            if bytes.len() > LABEL_MAX_BYTES {
                return Err(too_large().into());
            }
            file = Some((name, bytes.to_vec()));
        }
    }
    let Some((filename, bytes)) = file else {
        return Err(invalid("missing", &["body", "file"], "Field required", Value::Null));
    };
    let Some(mime) = label_mime(&bytes) else {
        return Err(ownhealth_core::Error::Upload("A label photo is a PNG, JPEG or WebP image.".into()).into());
    };
    let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    let (household_id, profile_id) = {
        let mut c = rt.pool.acquire().await?;
        let perm = writer(&mut c, &caller, &p).await?;
        owned(&mut c, "medication", record_id, &perm).await?;
        (perm.profile.household_id, perm.profile.id)
    };
    let owner = ownhealth_core::blobs::BlobOwner::Profile(profile_id);
    let store = rt.blobs.clone();
    let staged_one = tokio::task::spawn_blocking(move || store.stage(owner, &bytes[..]))
        .await
        .map_err(|e| ownhealth_core::Error::Other(e.into()))?
        .map_err(ownhealth_core::Error::from)?;
    let sha = staged_one.sha256().to_string();
    let mut staged = vec![staged_one];
    for _ in 0..3 {
        let hold = {
            let mut c = rt.pool.acquire().await?;
            ownhealth_core::blobs::hold_request_files(&mut c, household_id, profile_id, &[sha.as_str()]).await?
        };
        let mut tx = rt.pool.begin().await?;
        let perm = writer(&mut tx, &caller, &p).await?;
        if perm.profile.id != profile_id {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "profile_changed",
                "The profile changed during the upload. Upload the label photo again.",
            )
            .into());
        }
        // The profile comes before the medicine (`lock_set`), in the mode the file claim below needs: the
        // other way round this waits for the accept of an agent's change, or for the profile's deletion,
        // while that waits for the medicine.
        if !ownhealth_core::lock_set::lock_profile(&mut tx, profile_id, ownhealth_core::lock_set::RowMode::Share)
            .await?
        {
            return Err(ownhealth_core::Error::NotFound("The profile is unavailable.".into()).into());
        }
        owned(&mut tx, "medication", record_id, &perm).await?;
        // only the current version takes a new photo; older versions keep the ones they had
        ownhealth_core::lifecycle::lock_current(&mut tx, "medication_statement", record_id).await?;
        let claim = ownhealth_core::blobs::claim_writes(
            &mut tx,
            &[(owner, sha.as_str())],
            ownhealth_core::blobs::ClaimMode::Write,
        )
        .await?;
        if ownhealth_core::blobs::land_staged_held(&mut tx, claim, &hold, &mut staged)
            .await?
            .is_none()
        {
            continue;
        }
        let doc = ownhealth_core::documents::create_document(
            &mut tx,
            &ownhealth_core::documents::NewDocument {
                filename: Some(&filename),
                doc_type: Some("other"),
                ..ownhealth_core::documents::NewDocument::upload(
                    perm.profile.household_id,
                    Some(perm.profile.id),
                    &sha,
                    mime,
                    size,
                )
            },
        )
        .await?;
        rec::add_label(&mut tx, record_id, doc.id).await?;
        audit(
            &mut tx,
            &caller.0,
            &perm,
            "write",
            "medication_label",
            &[record_id.to_string(), doc.id.to_string()],
        )
        .await?;
        tx.commit().await?;
        return Ok((
            StatusCode::CREATED,
            Json(json!({"medication_id": record_id, "document_id": doc.id})),
        ));
    }
    Err(
        ownhealth_core::Error::Lifecycle("The upload waited too long to file its label photo. Upload it again.".into())
            .into(),
    )
}

// ------------------------------------------------------ manual observations ----

struct ManualIn {
    name: String,
    value: String,
    value_cmp: Option<String>,
    unit: Option<String>,
    ref_low: Option<Decimal>,
    ref_high: Option<Decimal>,
    ref_text: Option<String>,
    effective_at: Option<DateTime<FixedOffset>>,
    effective_precision: EffectivePrecision,
    note: Option<String>,
    category: Option<String>,
    loinc: Option<String>,
    value_code: Option<String>,
    corrects: Option<Uuid>,
    /// A correction that says the value has no range: the old range, its bounds and its flag go.
    clear_range: bool,
    /// The lab the person names; a correction that leaves it out keeps the corrected value's lab.
    lab: Option<String>,
    reason: Option<String>,
}

/// `^\d{1,7}-\d$`
fn loinc_shape(s: &str) -> bool {
    let s = s.strip_suffix('\n').unwrap_or(s);
    match s.split_once('-') {
        Some((a, b)) => {
            (1..=7).contains(&a.len())
                && a.chars().all(|c| c.is_ascii_digit())
                && b.len() == 1
                && b.chars().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

/// Parsed timing from `effective_at`: an aware instant, a calendar date only, or a naive datetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedEffective {
    Exact(DateTime<FixedOffset>),
    DateOnly(NaiveDate),
    NaiveDateTime,
}

fn date_only_instant(date: NaiveDate) -> DateTime<FixedOffset> {
    let noon = NaiveTime::from_hms_opt(12, 0, 0).expect("12:00:00 is valid");
    FixedOffset::east_opt(0)
        .expect("UTC offset is valid")
        .from_utc_datetime(&date.and_time(noon))
}

/// Parse an `effective_at` string: aware RFC 3339 datetime, ISO calendar date (`YYYY-MM-DD`),
/// or a valid-but-naive datetime (no offset).
fn parse_effective_field(s: &str) -> Result<ParsedEffective, ()> {
    let trimmed = s.trim();
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Ok(ParsedEffective::DateOnly(date));
    }
    if let Ok(dt) = ownhealth_core::pyjson::parse_datetime(trimmed) {
        return Ok(ParsedEffective::Exact(dt));
    }
    let t = trimmed.replacen(' ', "T", 1);
    if NaiveDateTime::parse_from_str(&t, "%Y-%m-%dT%H:%M:%S%.f").is_ok()
        || NaiveDateTime::parse_from_str(&t, "%Y-%m-%dT%H:%M").is_ok()
    {
        return Ok(ParsedEffective::NaiveDateTime);
    }
    Err(())
}

/// `ManualObservationIn`: every field checked, every failure listed as pydantic lists them.
fn manual_in(body: &Map<String, Value>) -> Result<ManualIn, Failure> {
    let mut errors: Vec<Value> = Vec::new();
    let mut err = |kind: &str, field: &str, msg: &str, input: Value| {
        errors.push(json!({"type": kind, "loc": ["body", field], "msg": msg, "input": input}));
    };
    let mut text = |field: &str, strip: bool, min: usize, max: usize, required: bool| -> Option<String> {
        match body.get(field) {
            None if required => {
                err("missing", field, "This field is missing.", Value::Object(body.clone()));
                None
            }
            None => None,
            Some(Value::Null) if !required => None,
            Some(Value::String(s)) => {
                let s = if strip { s.trim().to_string() } else { s.clone() };
                let n = s.chars().count();
                if n < min {
                    err("string_too_short", field, "The text is too short.", json!(s));
                    None
                } else if n > max {
                    err(
                        "string_too_long",
                        field,
                        &format!("The text is longer than {max} characters."),
                        json!(s),
                    );
                    None
                } else {
                    Some(s)
                }
            }
            Some(other) => {
                err("string_type", field, "The value is not text.", other.clone());
                None
            }
        }
    };
    let name = text("name", true, 1, 200, true);
    let value = text("value", false, 1, MANUAL_RESULT_MAX_LENGTH, true);
    let value_cmp_raw = text("value_cmp", true, 0, 4, false);
    let unit = text("unit", false, 0, 50, false);
    let ref_text = text("ref_text", false, 0, MANUAL_RESULT_MAX_LENGTH, false);
    let note = text("note", false, 0, 4000, false);
    let reason = text("reason", false, 0, 500, false);
    let category = text("category", false, 0, usize::MAX, false);
    let loinc = text("loinc", false, 0, usize::MAX, false);
    let value_code = text("value_code", true, 1, 40, false);
    let corrects = text("corrects", false, 0, usize::MAX, false);
    let lab = text("lab", true, 0, 120, false).filter(|l| !l.is_empty());
    let precision_raw = text("effective_precision", true, 1, 20, false);
    let value_cmp = match value_cmp_raw.as_deref().filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => match normalize_comparator(raw) {
            Some(c) => Some(c.to_string()),
            None => {
                err(
                    "literal_error",
                    "value_cmp",
                    "The comparator is not recognized. Valid comparators are <, <=, >, and >=.",
                    json!(raw),
                );
                None
            }
        },
    };
    let mut decimal_field = |field: &str| -> Option<Decimal> {
        match body.get(field) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => match normalize::parse_manual_decimal(s) {
                Some(d) => Some(d),
                None => {
                    err("decimal_parsing", field, "The value is not a number.", json!(s));
                    None
                }
            },
            Some(Value::Number(n)) => {
                // serde_json retains the literal, including digits an f64 would round away.
                let literal = n.to_string();
                let exact = match literal.split_once(['e', 'E']) {
                    Some((mantissa, _)) => {
                        Decimal::from_str_exact(mantissa).and_then(|_| Decimal::from_scientific(&literal))
                    }
                    None => Decimal::from_str_exact(&literal),
                };
                match exact {
                    Ok(d) => Some(d),
                    Err(_) => {
                        err(
                            "decimal_parsing",
                            field,
                            "The reference bound is not an exactly representable decimal.",
                            Value::Number(n.clone()),
                        );
                        None
                    }
                }
            }
            Some(other) => {
                err("decimal_type", field, "The value is not a number.", other.clone());
                None
            }
        }
    };
    let ref_low = decimal_field("ref_low");
    let ref_high = decimal_field("ref_high");
    let requested_precision = match precision_raw.as_deref() {
        None => None,
        Some("date") => Some(EffectivePrecision::Date),
        Some("exact") => Some(EffectivePrecision::Exact),
        Some(other) => {
            err(
                "literal_error",
                "effective_precision",
                "The time precision is neither 'date' nor 'exact'.",
                json!(other),
            );
            None
        }
    };
    let date_field = match body.get("date") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
            Ok(d) => Some(d),
            Err(_) => {
                err(
                    "date_from_datetime_parsing",
                    "date",
                    "The value is not a valid date.",
                    json!(s),
                );
                None
            }
        },
        Some(other) => {
            err("date_type", "date", "The value is not a valid date.", other.clone());
            None
        }
    };
    let effective_present = body.get("effective_at").is_some_and(|v| !v.is_null());
    let date_present = body.get("date").is_some_and(|v| !v.is_null());
    let mut effective_precision = EffectivePrecision::Exact;
    let effective = if effective_present && date_present {
        err(
            "value_error",
            "effective_at",
            "Both date and effective_at are set. Only one is accepted.",
            Value::Object(body.clone()),
        );
        None
    } else if date_present {
        if requested_precision == Some(EffectivePrecision::Exact) {
            err(
                "value_error",
                "effective_precision",
                "Exact precision needs a timestamp with a UTC offset.",
                json!("exact"),
            );
            None
        } else {
            effective_precision = EffectivePrecision::Date;
            date_field.map(|d| Some(date_only_instant(d)))
        }
    } else {
        match body.get("effective_at") {
            None | Some(Value::Null) => {
                err(
                    "missing",
                    "effective_at",
                    "This field is missing.",
                    Value::Object(body.clone()),
                );
                None
            }
            Some(Value::String(s)) => match parse_effective_field(s) {
                Ok(ParsedEffective::Exact(dt)) => {
                    if requested_precision == Some(EffectivePrecision::Date) {
                        effective_precision = EffectivePrecision::Date;
                        Some(Some(date_only_instant(dt.date_naive())))
                    } else {
                        effective_precision = EffectivePrecision::Exact;
                        Some(Some(dt))
                    }
                }
                Ok(ParsedEffective::DateOnly(d)) => {
                    if requested_precision == Some(EffectivePrecision::Exact) {
                        err(
                            "value_error",
                            "effective_precision",
                            "Exact precision needs a time of day and a UTC offset.",
                            json!("exact"),
                        );
                        None
                    } else {
                        effective_precision = EffectivePrecision::Date;
                        Some(Some(date_only_instant(d)))
                    }
                }
                Ok(ParsedEffective::NaiveDateTime) => Some(None),
                Err(()) => {
                    err(
                        "datetime_from_date_parsing",
                        "effective_at",
                        "The value is not a valid date or timestamp.",
                        json!(s),
                    );
                    None
                }
            },
            Some(other) => {
                err(
                    "datetime_type",
                    "effective_at",
                    "The value is not a valid timestamp.",
                    other.clone(),
                );
                None
            }
        }
    };
    if let Some(c) = &category
        && !CATEGORIES.contains(&c.as_str())
    {
        err(
            "literal_error",
            "category",
            "The category is not one of 'laboratory', 'vital-signs', 'survey', 'exam', or 'activity'.",
            json!(c),
        );
    }
    if let Some(l) = &loinc
        && !loinc_shape(l)
    {
        err(
            "string_pattern_mismatch",
            "loinc",
            "The LOINC code needs 1 to 7 digits, a hyphen, and a final digit.",
            json!(l),
        );
    }
    // a coded answer is taken only for a question whose answers we know: the smoking status
    if let Some(c) = &value_code
        && (loinc.as_deref() != Some(SMOKING_LOINC) || !SMOKING.iter().any(|(k, _)| k == c))
    {
        err(
            "value_error",
            "value_code",
            "The code is not a SNOMED CT smoking status answer for LOINC 72166-2.",
            json!(c),
        );
    }
    // a coded answer is a survey answer, never a lab value: no category means survey, another one is refused
    let category = match (&value_code, category) {
        (Some(_), None) => Some("survey".to_string()),
        (Some(_), Some(c)) if c != "survey" => {
            err(
                "value_error",
                "category",
                "A coded answer belongs to the survey category.",
                json!(c),
            );
            None
        }
        (_, c) => c,
    };
    // `clear_range: true` on a correction: the value has no reference range, so the old one goes.
    // Left out, a correction keeps the stored range; a range sent with it replaces it.
    let clear_range = match body.get("clear_range") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(other) => {
            err(
                "bool_type",
                "clear_range",
                "The value is not true or false.",
                other.clone(),
            );
            false
        }
    };
    if clear_range && corrects.is_none() {
        err(
            "value_error",
            "clear_range",
            "Only a correction (corrects) can clear a reference range.",
            json!(true),
        );
    }
    if clear_range
        && (ref_low.is_some() || ref_high.is_some() || ref_text.as_deref().is_some_and(|t| !t.trim().is_empty()))
    {
        err(
            "value_error",
            "clear_range",
            "Send either a new reference range or clear_range, not both.",
            json!(true),
        );
    }
    let corrects_id = match &corrects {
        Some(c) => match Uuid::parse_str(c) {
            Ok(u) => Some(u),
            Err(_) => {
                err("uuid_parsing", "corrects", "The value is not a valid UUID.", json!(c));
                None
            }
        },
        None => None,
    };
    if !errors.is_empty() {
        return Err(Failure::Validation(errors));
    }
    let (Some(name), Some(value), Some(effective_at)) = (name, value, effective) else {
        return Err(Failure::Validation(Vec::new()));
    };
    Ok(ManualIn {
        name,
        value,
        value_cmp,
        unit,
        ref_low,
        ref_high,
        ref_text,
        effective_at,
        effective_precision,
        note,
        category,
        loinc,
        value_code,
        corrects: corrects_id,
        clear_range,
        lab,
        reason,
    })
}

async fn manual_observation(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let body = manual_in(&body_object(body)?)?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    let Some(effective_at) = body.effective_at else {
        return Err(bad_input("effective_at needs a UTC offset.").into());
    };
    let Some(user_id) = caller.0.user_id else {
        return Err(ApiError::unauthenticated().into());
    };
    let previous = if let Some(id) = body.corrects {
        let row = get_observation_for_profile(&mut tx, perm.profile.id, id)
            .await?
            .filter(|row| {
                let scope = category_scope(&row.category);
                perm.has(scope) && (row.sensitivity.is_empty() || perm.may_read_sensitive(scope))
            })
            .ok_or_else(|| unknown("No such observation."))?;
        // a value read from a report shows the report's issuer as its lab: a lab typed on its correction
        // would be stored and never shown, so it is refused instead of dropped
        if row.document_id.is_some() && body.lab.is_some() {
            return Err(bad_input("The lab of a value read from a report is the report's issuer.").into());
        }
        Some(row)
    } else {
        None
    };
    // A correction that names only the stored value's day keeps the stored timing, whatever its
    // precision: the biomarker screen corrects what was measured, never when, and sends only the day
    // it shows. A value with no stated time keeps none, rather than taking that day's noon.
    let kept_timing = previous.as_ref().and_then(|prev| {
        let same_day = [prev.local_date(), prev.effective_at.date_naive()].contains(&effective_at.date_naive());
        (body.effective_precision == EffectivePrecision::Date && same_day).then(|| prev.timing())
    });
    // one timing judges the range and is stored, for a new entry and a correction alike
    let timing = kept_timing.unwrap_or_else(|| EffectiveTiming::new(effective_at, body.effective_precision));
    let effective_at = timing.at();
    let prepared = match prepare_manual_observation(
        &mut tx,
        &ManualBuildIn {
            profile_id: perm.profile.id,
            user_id,
            name: body.name.trim(),
            value: &body.value,
            value_cmp: body.value_cmp.as_deref(),
            unit: body.unit.as_deref(),
            ref_low: body.ref_low,
            ref_high: body.ref_high,
            ref_text: body.ref_text.as_deref(),
            timing,
            category: body.category.as_deref(),
            loinc: body.loinc.as_deref(),
            value_code: body.value_code.as_deref(),
            previous: previous.as_ref(),
            // a writer without reproductive read gets no warning a recorded pregnancy decides
            reproductive_facts: perm.may_read_sensitive(category_scope(
                body.category
                    .as_deref()
                    .or(previous.as_ref().map(|p| p.category.as_str()))
                    .unwrap_or("laboratory"),
            )),
            clear_range: body.clear_range,
        },
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(ownhealth_core::Error::Invalid(msg)) => return Err(bad_input(&msg).into()),
        Err(e) => return Err(e.into()),
    };
    let obs = prepared.observation;
    let warnings = prepared.warnings;
    // the lab the person named, or for a correction that names none, the corrected value's own
    let lab = match (&body.lab, &previous) {
        (Some(lab), _) => Some(lab.clone()),
        (None, Some(prev)) => sqlx::query_scalar::<_, Option<String>>("select lab from src where id = $1")
            .bind(&prev.src_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten(),
        (None, None) => None,
    };
    let src_in = SrcIn {
        profile_id: Some(perm.profile.id),
        label: Some("manual".into()),
        lab,
        ..SrcIn::manual(Some(user_id))
    };
    let src = SrcRef::New(src_in.clone());
    let mut linked = false;
    let committed = match previous {
        Some(previous) => {
            if !previous.sensitivity.is_empty() && !perm.may_read_sensitive(category_scope(&obs.category)) {
                return Err(
                    ownhealth_core::Error::access_denied("insufficient_scope", "This needs read:sensitive.").into(),
                );
            }
            let reason = body.reason.as_deref().filter(|r| !r.is_empty()).unwrap_or("corrected");
            let committed = correct_observation(&mut tx, &previous, obs, &src, reason, user_id, &timing).await?;
            // the value's journal notes follow it to the corrected row, as they do for an MCP correction
            ownhealth_core::notes::copy_journal_notes(&mut tx, &previous, &committed.src_id, None).await?;
            committed
        }
        None => {
            // the same entry already stored exactly as typed (a result saved twice): cite this entry as
            // one more source of that row instead of storing a copy. Only a current row the caller may
            // read is reused; another time, precision, range, flag or lab is a new fact, stored as before.
            let same = ownhealth_core::dedup::same_manual_observations(
                &mut tx,
                &obs,
                body.effective_precision.as_str(),
                src_in.lab.as_deref(),
            )
            .await?
            .into_iter()
            .find(|row| {
                let scope = category_scope(&row.category);
                perm.has(scope) && (row.sensitivity.is_empty() || perm.may_read_sensitive(scope))
            });
            // the row is cited only while it is still live (locked until commit); one replaced since
            // it was found is not reused, and the entry is stored as its own row
            let same = match same {
                Some(row) => ownhealth_core::dedup::lock_live_observation(&mut tx, row.id)
                    .await?
                    .then_some(row),
                None => None,
            };
            match same {
                Some(row) => {
                    // the answer shows the stored row, which is a read of it
                    let scope = category_scope(&row.category);
                    perm.record_read(&[scope]);
                    if !row.sensitivity.is_empty() {
                        perm.record_read(&["read:sensitive"]);
                    }
                    let src_id = create_src(&mut tx, &src_in).await?;
                    ownhealth_core::dedup::link_observation(&mut tx, row.id, &src_id, None).await?;
                    linked = true;
                    ownhealth_core::observations::Committed { id: row.id, src_id }
                }
                None => {
                    commit_observation(
                        &mut tx,
                        &obs,
                        &src,
                        CommitOptions {
                            reviewed_by: Some(user_id),
                            ..CommitOptions::new("person")
                        }
                        .with_timing(&timing),
                    )
                    .await?
                }
            }
        }
    };
    let row = get_observation(&mut tx, committed.id)
        .await?
        .ok_or_else(|| unknown("No such observation."))?;
    if let Some(note) = body.note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        let lang: Option<String> = sqlx::query_scalar("select locale from app_user where id = $1")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
        let lang = lang.filter(|l| !l.is_empty()).unwrap_or_else(|| "es".into());
        let text: String = note.chars().take(4000).collect();
        // the note belongs to the observation, so it attaches to the observation's own source: for a
        // linked entry that is the stored row's, not the new entry's
        let attach_to = if linked { &row.src_id } else { &committed.src_id };
        sqlx::query(
            "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, effective_at, src_id, sensitivity) \
             values ($1, 'journal', 'person', $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(perm.profile.id)
        .bind(user_id)
        .bind(&lang)
        .bind(attach_to)
        .bind(text)
        .bind(effective_at)
        .bind(&committed.src_id)
        .bind(&row.sensitivity)
        .execute(&mut *tx)
        .await?;
    }
    // a linked or corrected row may come from a lab report: its group names the report's lab, shown by
    // the rule every read of the group uses
    let groups =
        ownhealth_core::issuer::shown_groups(&mut tx, &perm, perm.profile.id, [row.alias_group.as_str()]).await?;
    let alias_group = groups.group_shown(&row.alias_group).into_owned();
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "write",
        "observation",
        &[committed.id.to_string()],
    )
    .await?;
    tx.commit().await?;
    let mut out = json!({
        "id": row.id,
        "src": row.src_id,
        "status": row.status,
        "supersedes": row.supersedes,
        "printed_name": row.printed_name,
        "printed_value": row.printed_value,
        "printed_unit": row.printed_unit,
        "alias_group": alias_group,
        "effective_at": pydantic_datetime_utc(&row.effective_at),
    });
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
    if body.clear_range {
        // a client that asked to clear checks this: a server without `clear_range` keeps the range
        out["range_cleared"] =
            json!(row.printed_ref_range.is_none() && row.ref_low.is_none() && row.ref_high.is_none());
    }
    if let Some(code) = body.loinc.as_deref().filter(|s| !s.is_empty())
        && !normalize::tables::loinc_codes().contains_key(code)
    {
        out["checks"] = json!([{"name": "loinc", "ok": false, "reason": "loinc_unknown"}]);
    }
    if linked {
        // the stored observation, now with this entry as one more source: nothing new was created, so
        // the id is not this request's to undo
        out["linked"] = json!(true);
        return Ok((StatusCode::OK, Json(out)));
    }
    Ok((StatusCode::CREATED, Json(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loinc_pattern() {
        assert!(loinc_shape("2276-4") && loinc_shape("1234567-8"));
        assert!(!loinc_shape("12345678-1") && !loinc_shape("2276-44") && !loinc_shape("-4") && !loinc_shape("x-1"));
    }

    #[test]
    fn naive_aware_and_date_only_effective_times() {
        assert!(matches!(
            parse_effective_field("2026-11-06T08:00:00+01:00"),
            Ok(ParsedEffective::Exact(_))
        ));
        assert_eq!(
            parse_effective_field("2026-11-06"),
            Ok(ParsedEffective::DateOnly(
                NaiveDate::from_ymd_opt(2026, 11, 6).expect("valid date")
            ))
        );
        assert_eq!(
            parse_effective_field("2026-11-06T08:00:00"),
            Ok(ParsedEffective::NaiveDateTime)
        );
        assert!(parse_effective_field("yesterday").is_err());
    }
}
