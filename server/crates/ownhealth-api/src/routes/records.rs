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
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Permission, Principal, PrincipalKind};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::observations::{
    CommitOptions, EffectivePrecision, category_scope, commit_observation, correct_observation, get_observation,
    get_observation_for_profile,
};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::pyjson::pydantic_datetime_utc;

use crate::validate::pydantic_datetimes;
use ownhealth_core::records::{self as rec, RecordIn, RecordOptions};
use ownhealth_ingest_structured::manual::{
    ManualValueKind, future as manual_future, normalize_comparator, parse_manual_value,
};
use ownhealth_normalize as normalize;
use ownhealth_rules::calc::cardio::{SMOKING, SMOKING_LOINC};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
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
    let refused = |errors: Vec<Value>| Failure::Api(bad_input("Invalid record.").with("errors", json!(errors)));
    lax_record(kind, &mut data, previous).map_err(refused)?;
    RecordIn::from_json(kind, Value::Object(data)).map_err(|e| refused(vec![json!({"msg": e.to_string()})]))
}

/// A field of a record model as pydantic types it.
#[derive(Clone, Copy)]
enum Field {
    Str,
    OptStr,
    OptDate,
    OptDatetime,
    OptInt,
    Literal(&'static [&'static str]),
    /// A code whose old, already stored value may be kept even if it is no longer supported.
    Status(&'static [&'static str]),
    OptLiteral(&'static [&'static str]),
    Sensitivity,
    /// `[{system?, code, display?}]`, the codings of a medicine as received.
    OptCodes,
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
            ("dose_number", OptInt, false),
            ("lot", OptStr, false),
        ],
        "procedure" => &[("text", Str, true), CODED[0], CODED[1], ("performed", OptDate, false)],
        "visit" => &[
            ("class", OptStr, false),
            ("provider_name", OptStr, false),
            ("period_start", OptDatetime, true),
            ("period_end", OptDatetime, false),
            ("reason_text", OptStr, false),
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
                | Field::OptInt
                | Field::OptLiteral(_)
                | Field::OptCodes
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
            Field::OptInt => match crate::validate::lax_int(v) {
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
    perm: &Permission,
    kind: &str,
    rows: &[Map<String, Value>],
) -> Result<Vec<Value>, ApiError> {
    let mut out: Vec<Value> = rows.iter().map(|r| record_out(kind, r)).collect();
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

async fn one_out(conn: &mut PgConnection, perm: &Permission, kind: &str, id: Uuid) -> Result<Value, ApiError> {
    let row = fetch(conn, kind, id).await?;
    let mut out = records_out(conn, perm, kind, std::slice::from_ref(&row)).await?;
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
    let items = records_out(&mut tx, &perm, kind, &rows).await?;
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
    let mut result = records_out(&mut tx, &perm, kind, &[row]).await?;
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
    let row = one_out(&mut tx, &perm, kind, committed.id).await?;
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
    let row = one_out(&mut tx, &perm, kind, committed.id).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(row)))
}

/// `RetractIn.reason`: a string of 1 to 500 characters.
fn retract_reason(body: &Map<String, Value>) -> Result<String, Failure> {
    match body.get("reason") {
        None => Err(invalid(
            "missing",
            &["body", "reason"],
            "Field required",
            Value::Object(body.clone()),
        )),
        Some(Value::String(s)) if s.chars().count() < 1 => Err(invalid(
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
    let row = one_out(&mut tx, &perm, kind, record_id).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(row)))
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
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    owned(&mut tx, "medication", record_id, &perm).await?;
    // only the current version takes a new photo; older versions keep the ones they had
    ownhealth_core::lifecycle::lock_current(&mut tx, "medication_statement", record_id).await?;
    let blobs = rt.blobs.clone();
    let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    let owner = ownhealth_core::blobs::BlobOwner::Profile(perm.profile.id);
    let sha = tokio::task::spawn_blocking(move || blobs.put_bytes(owner, &bytes))
        .await
        .map_err(|e| ownhealth_core::Error::Other(e.into()))?
        .map_err(ownhealth_core::Error::from)?;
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
    Ok((
        StatusCode::CREATED,
        Json(json!({"medication_id": record_id, "document_id": doc.id})),
    ))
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
                err("missing", field, "Field required", Value::Object(body.clone()));
                None
            }
            None => None,
            Some(Value::Null) if !required => None,
            Some(Value::String(s)) => {
                let s = if strip { s.trim().to_string() } else { s.clone() };
                let n = s.chars().count();
                if n < min {
                    err(
                        "string_too_short",
                        field,
                        &format!("String should have at least {min} character"),
                        json!(s),
                    );
                    None
                } else if n > max {
                    err(
                        "string_too_long",
                        field,
                        &format!("String should have at most {max} characters"),
                        json!(s),
                    );
                    None
                } else {
                    Some(s)
                }
            }
            Some(other) => {
                err("string_type", field, "Input should be a valid string", other.clone());
                None
            }
        }
    };
    let name = text("name", true, 1, 200, true);
    let value = text("value", true, 1, 100, true);
    let value_cmp_raw = text("value_cmp", true, 0, 4, false);
    let unit = text("unit", false, 0, 50, false);
    let ref_text = text("ref_text", true, 0, 100, false).filter(|s| !s.is_empty());
    let note = text("note", false, 0, 4000, false);
    let reason = text("reason", false, 0, 500, false);
    let category = text("category", false, 0, usize::MAX, false);
    let loinc = text("loinc", false, 0, usize::MAX, false);
    let value_code = text("value_code", true, 1, 40, false);
    let corrects = text("corrects", false, 0, usize::MAX, false);
    let precision_raw = text("effective_precision", true, 1, 20, false);
    let value_cmp = match value_cmp_raw.as_deref().filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => match normalize_comparator(raw) {
            Some(c) => Some(c.to_string()),
            None => {
                err(
                    "literal_error",
                    "value_cmp",
                    "Comparator must be <, <=, >, or >=",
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
            Some(Value::String(s)) => {
                let norm = s.trim().replace('−', "-").replace(',', ".");
                let ok_chars =
                    !norm.is_empty() && norm.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-'));
                match ok_chars.then(|| norm.parse::<Decimal>().ok()).flatten() {
                    Some(d) => Some(d),
                    None => {
                        err("decimal_parsing", field, "Input should be a valid number", json!(s));
                        None
                    }
                }
            }
            Some(Value::Number(n)) => match n.to_string().parse::<Decimal>() {
                Ok(d) => Some(d),
                Err(_) => {
                    err(
                        "decimal_parsing",
                        field,
                        "Input should be a valid number",
                        Value::Number(n.clone()),
                    );
                    None
                }
            },
            Some(other) => {
                err("decimal_type", field, "Input should be a valid number", other.clone());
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
                "Input should be 'date' or 'exact'",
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
                    "Input should be a valid date",
                    json!(s),
                );
                None
            }
        },
        Some(other) => {
            err("date_type", "date", "Input should be a valid date", other.clone());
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
            "Value error, send either effective_at or date, not both",
            Value::Object(body.clone()),
        );
        None
    } else if date_present {
        if requested_precision == Some(EffectivePrecision::Exact) {
            err(
                "value_error",
                "effective_precision",
                "Value error, exact precision requires effective_at with a UTC offset",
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
                err("missing", "effective_at", "Field required", Value::Object(body.clone()));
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
                            "Value error, exact precision requires a time of day and UTC offset",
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
                        "Input should be a valid datetime or date, invalid character in year",
                        json!(s),
                    );
                    None
                }
            },
            Some(other) => {
                err(
                    "datetime_type",
                    "effective_at",
                    "Input should be a valid datetime",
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
            "Input should be 'laboratory', 'vital-signs', 'survey', 'exam' or 'activity'",
            json!(c),
        );
    }
    if let Some(l) = &loinc
        && !loinc_shape(l)
    {
        err(
            "string_pattern_mismatch",
            "loinc",
            "String should match pattern '^\\d{1,7}-\\d$'",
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
            "Value error, a value_code is a SNOMED CT smoking status answer to loinc 72166-2",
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
                "Value error, a value_code answer has category survey",
                json!(c),
            );
            None
        }
        (_, c) => c,
    };
    let corrects_id = match &corrects {
        Some(c) => match Uuid::parse_str(c) {
            Ok(u) => Some(u),
            Err(_) => {
                err("uuid_parsing", "corrects", "Input should be a valid UUID", json!(c));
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
    if let Some(why) = manual_future(effective_at, Utc::now()) {
        return Err(bad_input(why).into());
    }
    let parsed_value = if body.value_code.is_none() {
        Some(parse_manual_value(body.value.trim(), body.value_cmp.as_deref()).map_err(bad_input)?)
    } else {
        None
    };
    if body.ref_text.is_some() && (body.ref_low.is_some() || body.ref_high.is_some()) {
        return Err(bad_input("Send either numeric reference bounds or a text reference range, not both.").into());
    }
    if let (Some(lo), Some(hi)) = (body.ref_low, body.ref_high)
        && lo >= hi
    {
        return Err(bad_input("Reference low must be lower than reference high.").into());
    }
    if let Some(ref pv) = parsed_value
        && !matches!(pv, ManualValueKind::Numeric { .. })
        && (body.ref_low.is_some() || body.ref_high.is_some())
    {
        return Err(bad_input("Numeric reference bounds require a numeric value.").into());
    }
    let previous = if let Some(id) = body.corrects {
        let row = get_observation_for_profile(&mut tx, perm.profile.id, id)
            .await?
            .filter(|row| {
                let scope = category_scope(&row.category);
                perm.has(scope) && (row.sensitivity.is_empty() || perm.may_read_sensitive(scope))
            })
            .ok_or_else(|| unknown("No such observation."))?;
        Some(row)
    } else {
        None
    };
    let Some(user_id) = caller.0.user_id else {
        return Err(ApiError::unauthenticated().into());
    };
    let is_text_result = matches!(
        parsed_value,
        Some(ManualValueKind::Qualitative { .. } | ManualValueKind::Titre { .. })
    );
    let unit = if is_text_result {
        None
    } else {
        body.unit.as_deref().map(str::trim).filter(|u| !u.is_empty())
    };
    let lang: Option<String> = sqlx::query_scalar("select locale from app_user where id = $1")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
    let lang = lang.filter(|l| !l.is_empty()).unwrap_or_else(|| "es".into());
    if let Some(rt) = body.ref_text.as_deref() {
        let is_titre = normalize::parse_titre(rt).is_some();
        let parsed_ranges = if is_titre {
            Vec::new()
        } else {
            normalize::parse_range(rt, &lang, unit)?
        };
        if !is_titre && parsed_ranges.is_empty() {
            return Err(bad_input("Reference range could not be understood.").into());
        }
        if parsed_ranges
            .iter()
            .any(|r| matches!((r.low, r.high), (Some(lo), Some(hi)) if lo >= hi))
        {
            return Err(bad_input("Reference low must be lower than reference high.").into());
        }
    }
    let printed_value: String = match &parsed_value {
        Some(
            ManualValueKind::Numeric { printed, .. }
            | ManualValueKind::Qualitative { printed, .. }
            | ManualValueKind::Titre { printed, .. },
        ) => printed.clone(),
        None => body.value.trim().to_string(),
    };
    let printed_range: Option<String> = if let Some(rt) = body.ref_text.as_deref() {
        Some(rt.to_string())
    } else {
        match (body.ref_low, body.ref_high) {
            (Some(lo), Some(hi)) => Some(format!("{lo} - {hi}")),
            (None, Some(hi)) => Some(format!("≤ {hi}")),
            (Some(lo), None) => Some(format!("≥ {lo}")),
            (None, None) => previous.as_ref().and_then(|row| row.printed_ref_range.clone()),
        }
    };
    let mut obs = normalize::normalize_row(
        &mut tx,
        &normalize::RowIn {
            profile_id: perm.profile.id,
            printed_name: body.name.trim(),
            printed_value: &printed_value,
            printed_unit: unit,
            printed_range: printed_range.as_deref(),
            printed_flag: None,
            effective_at,
            lang: &lang,
            specimen: previous.as_ref().and_then(|row| row.specimen.as_deref()),
            provider: None,
            loinc: body.loinc.as_deref(),
            method: previous.as_ref().and_then(|row| row.method.as_deref()),
            document_id: previous.as_ref().and_then(|row| row.document_id),
        },
    )
    .await?
    .observation;
    obs.source_kind = "self_reported".into();
    obs.document_id = None;
    obs.candidate_row_id = None;
    let category = body
        .category
        .as_deref()
        .or_else(|| previous.as_ref().map(|row| row.category.as_str()));
    if let Some(category) = category {
        obs.category = category.into();
    }
    if let Some(l) = body.loinc.as_deref().filter(|l| !l.is_empty()) {
        obs.loinc = Some(l.into());
    }
    match &parsed_value {
        Some(ManualValueKind::Titre { comparator, printed }) => {
            obs.value_num = None;
            obs.value_cmp = comparator.map(String::from);
            obs.value_text = Some(printed.clone());
            obs.value_code = None;
            obs.value_canonical = None;
            obs.unit_canonical = None;
            obs.unit_ucum = None;
            obs.printed_unit = None;
            obs.ref_low = None;
            obs.ref_high = None;
            obs.interpretation = printed_range
                .as_deref()
                .and_then(|r| normalize::interpret_titre(printed, r))
                .map(String::from);
        }
        Some(ManualValueKind::Qualitative { printed, .. }) => {
            obs.value_num = None;
            obs.value_cmp = None;
            obs.value_text = Some(printed.clone());
            obs.value_canonical = None;
            obs.unit_canonical = None;
            obs.unit_ucum = None;
            obs.printed_unit = None;
        }
        Some(ManualValueKind::Numeric { comparator, .. }) => {
            obs.value_cmp = comparator.map(String::from);
            if body.ref_low.is_some() || body.ref_high.is_some() {
                let explicit_ref = normalize::RefRange {
                    low: body.ref_low,
                    high: body.ref_high,
                    text: printed_range.clone().unwrap_or_default(),
                    applies_to: json!({}),
                    low_inclusive: true,
                    high_inclusive: true,
                    text_code: None,
                };
                obs.ref_low = body.ref_low;
                obs.ref_high = body.ref_high;
                obs.interpretation =
                    normalize::interpret(obs.value_num, None, Some(&explicit_ref), obs.value_cmp.as_deref())
                        .map(String::from);
            }
        }
        None => {}
    }
    if let Some(code) = body.value_code.as_deref() {
        obs.value_code = Some(code.into());
        obs.value_num = None;
        obs.value_cmp = None;
        obs.value_canonical = None;
        obs.unit_canonical = None;
        obs.interpretation = None;
    }
    let src = SrcRef::New(SrcIn {
        profile_id: Some(perm.profile.id),
        label: Some("manual".into()),
        ..SrcIn::manual(Some(user_id))
    });
    let committed = match previous {
        Some(previous) => {
            if !previous.sensitivity.is_empty() && !perm.may_read_sensitive(category_scope(&obs.category)) {
                return Err(
                    ownhealth_core::Error::access_denied("insufficient_scope", "This needs read:sensitive.").into(),
                );
            }
            let reason = body.reason.as_deref().filter(|r| !r.is_empty()).unwrap_or("corrected");
            correct_observation(&mut tx, &previous, obs, &src, reason, user_id, body.effective_precision).await?
        }
        None => {
            commit_observation(
                &mut tx,
                &obs,
                &src,
                CommitOptions {
                    reviewed_by: Some(user_id),
                    effective_precision: body.effective_precision,
                    ..CommitOptions::new("person")
                },
            )
            .await?
        }
    };
    let row = get_observation(&mut tx, committed.id)
        .await?
        .ok_or_else(|| unknown("No such observation."))?;
    if let Some(note) = body.note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        let text: String = note.chars().take(4000).collect();
        sqlx::query(
            "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, effective_at, src_id, sensitivity) \
             values ($1, 'journal', 'person', $2, $3, $4, $5, $6, $4, $7)",
        )
        .bind(perm.profile.id)
        .bind(user_id)
        .bind(&lang)
        .bind(&committed.src_id)
        .bind(text)
        .bind(effective_at)
        .bind(&row.sensitivity)
        .execute(&mut *tx)
        .await?;
    }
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
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": row.id,
            "src": row.src_id,
            "status": row.status,
            "supersedes": row.supersedes,
            "printed_name": row.printed_name,
            "printed_value": row.printed_value,
            "printed_unit": row.printed_unit,
            "alias_group": row.alias_group,
            "effective_at": pydantic_datetime_utc(&row.effective_at),
        })),
    ))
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
