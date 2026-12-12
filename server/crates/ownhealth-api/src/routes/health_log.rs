//! Health log records (doses taken or skipped, and the kinds that follow): one collection per kind
//! under `/profiles/{p}/<path>`, all served by the shared engine in `ownhealth_core::health_log`.
//!
//! Reads require `read:records` (and `read:sensitive` for a kind that always carries a label) and
//! write one audit event. Writes require the role action `write`
//! and a browser session: tokens are refused here, as for care plans (an agent proposes through MCP
//! `propose_change`, and a person reviews). A correction is a patch: a field it omits keeps its
//! value, a field set to `null` is cleared, and the labels carry over unless it names new ones.

use std::collections::{HashMap, HashSet};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Permission, Principal, PrincipalKind};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::health_log::{self as log, KINDS, KindSpec, WriteOptions};
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::ApiError;
use crate::extract::Caller;

type Answer = Result<(StatusCode, Json<Value>), ApiError>;
type Spec = &'static KindSpec;

pub const LINK_READ_ONLY: &str =
    "Only someone who can see every record can change a link. You can retract this version and add a new one.";

pub fn router() -> Router<Runtime> {
    let mut router = Router::new();
    for &spec in KINDS {
        let base = format!("/profiles/{{p}}/{}", spec.path);
        router = router
            .route(
                &base,
                get(
                    move |State(rt): State<Runtime>,
                          caller: Caller,
                          Path(p): Path<String>,
                          Query(q): Query<Vec<(String, String)>>| { list(spec, rt, caller, p, q) },
                )
                .post(
                    move |State(rt): State<Runtime>,
                          caller: Caller,
                          Path(p): Path<String>,
                          body: Result<Json<Value>, JsonRejection>| {
                        add(spec, rt, caller, p, body)
                    },
                ),
            )
            .route(
                &format!("{base}/{{log_id}}"),
                get(
                    move |State(rt): State<Runtime>, caller: Caller, Path((p, id)): Path<(String, String)>| {
                        read(spec, rt, caller, p, id)
                    },
                ),
            )
            .route(
                &format!("{base}/{{log_id}}/correct"),
                post(
                    move |State(rt): State<Runtime>,
                          caller: Caller,
                          Path((p, id)): Path<(String, String)>,
                          body: Result<Json<Value>, JsonRejection>| {
                        correct(spec, rt, caller, p, id, body)
                    },
                ),
            )
            .route(
                &format!("{base}/{{log_id}}/retract"),
                post(
                    move |State(rt): State<Runtime>,
                          caller: Caller,
                          Path((p, id)): Path<(String, String)>,
                          body: Result<Json<Value>, JsonRejection>| {
                        retract(spec, rt, caller, p, id, body)
                    },
                ),
            );
    }
    router
}

fn bad_input(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", message)
}

fn unknown(spec: Spec) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "unknown",
        format!("No such {}.", spec.kind.replace('_', " ")),
    )
}

fn link_read_only() -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "link_read_only", LINK_READ_ONLY)
}

async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    action: &str,
    spec: Spec,
    ids: &[String],
) -> Result<(), ApiError> {
    let via = if principal.kind == PrincipalKind::Token {
        "api"
    } else {
        "ui"
    };
    let mut ev = AuditEvent::new(principal.actor_kind(), via, action);
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.tool = Some("health_log".into());
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some(spec.kind.into());
    ev.resource_ids = Some(ids.to_vec());
    ev.rows_out = Some(i32::try_from(ids.len()).unwrap_or(i32::MAX));
    write_audit(conn, &ev).await?;
    Ok(())
}

fn body_object(body: Result<Json<Value>, JsonRejection>) -> Result<Map<String, Value>, ApiError> {
    match body {
        Ok(Json(Value::Object(m))) => Ok(m),
        Ok(Json(_)) => Err(bad_input("Request body must be a JSON object.")),
        Err(e) => Err(bad_input(format!("Invalid JSON body: {e}"))),
    }
}

fn uuid_param(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| bad_input("id: must be a valid UUID."))
}

fn history_param(q: &[(String, String)]) -> Result<bool, ApiError> {
    match q
        .iter()
        .rev()
        .find(|(k, _)| k == "history")
        .map(|(_, v)| v.to_ascii_lowercase())
        .as_deref()
    {
        None | Some("0" | "false" | "no" | "off") => Ok(false),
        Some("1" | "true" | "yes" | "on") => Ok(true),
        Some(_) => Err(bad_input("history: must be a boolean.")),
    }
}

/// Keep the reason a dose was skipped separate from the reason for correcting the record.
struct Body {
    fields: Map<String, Value>,
    labels: Option<Vec<String>>,
    reason: Option<String>,
}

fn split_body(mut body: Map<String, Value>, reason_key: &str) -> Result<Body, ApiError> {
    let labels = match body.shift_remove("sensitivity") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|v| v.as_str().map(ToOwned::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| bad_input("sensitivity: each entry must be a string."))?,
        ),
        Some(_) => return Err(bad_input("sensitivity: must be an array of strings.")),
    };
    let reason = match body.shift_remove(reason_key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().chars().count() > 500 => {
            return Err(bad_input(format!("{reason_key}: must be at most 500 characters.")));
        }
        Some(Value::String(s)) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Some(_) => return Err(bad_input(format!("{reason_key}: must be a string."))),
    };
    Ok(Body {
        fields: body,
        labels,
        reason,
    })
}

/// Labels need `read:sensitive`, and so does a kind that always carries one.
fn check_labels(spec: Spec, labels: Option<&[String]>, perm: &Permission) -> Result<(), ApiError> {
    let wants = labels.is_some_and(|l| !l.is_empty()) || !spec.forced_labels.is_empty();
    if wants && !perm.may_read_sensitive("read:records") {
        return Err(ownhealth_core::Error::access_denied("insufficient_scope", "This needs read:sensitive.").into());
    }
    Ok(())
}

/// A kind whose every record carries a label (pregnancies) is refused outright to a reader without
/// `read:sensitive`, so an empty list never reads as "there are none".
fn check_reader(spec: Spec, perm: &Permission) -> Result<(), ApiError> {
    if !spec.forced_labels.is_empty() && !perm.may_read_sensitive("read:records") {
        return Err(ownhealth_core::Error::access_denied("insufficient_scope", "This needs read:sensitive.").into());
    }
    Ok(())
}

fn manual_src(principal: &Principal, profile_id: Uuid) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(profile_id),
        label: Some("manual".into()),
        ..SrcIn::manual(principal.user_id)
    })
}

/// The API shape of stored versions: the kind's fields, the version metadata and the source.
/// A link the reader cannot see reads as `null`.
pub async fn records_out(
    conn: &mut PgConnection,
    spec: Spec,
    perm: &Permission,
    rows: &[Map<String, Value>],
) -> Result<Vec<Value>, ApiError> {
    let sensitive = perm.may_read_sensitive("read:records");
    let mut visible: HashMap<&str, HashSet<Uuid>> = HashMap::new();
    for (name, target) in spec.links() {
        let ids: Vec<Uuid> = rows
            .iter()
            .filter_map(|r| r.get(name).and_then(Value::as_str))
            .filter_map(|s| Uuid::parse_str(s).ok())
            .collect();
        let ids = if perm.has("read:records") { ids } else { Vec::new() };
        visible.insert(
            name,
            log::visible_links(conn, target, perm.profile.id, &ids, sensitive).await?,
        );
    }
    Ok(rows
        .iter()
        .map(|row| {
            let field = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
            let mut out = Map::new();
            out.insert("id".into(), field("id"));
            out.insert("kind".into(), json!(spec.kind));
            for f in spec.fields {
                let value = match visible.get(f.name) {
                    Some(ids) => row
                        .get(f.name)
                        .and_then(Value::as_str)
                        .and_then(|s| Uuid::parse_str(s).ok())
                        .filter(|id| ids.contains(id))
                        .map_or(Value::Null, |id| json!(id)),
                    None => field(f.name),
                };
                out.insert(f.name.into(), value);
            }
            for k in [
                "effective_at",
                "recorded_at",
                "accepted_by",
                "status",
                "status_reason",
                "supersedes",
                "superseded_at",
                "sensitivity",
            ] {
                out.insert(k.into(), field(k));
            }
            out.insert("src".into(), field("src_id"));
            Value::Object(out)
        })
        .collect())
}

async fn one_out(conn: &mut PgConnection, spec: Spec, perm: &Permission, id: Uuid) -> Result<Value, ApiError> {
    let row = log::get(&mut *conn, spec, perm.profile.id, id, true)
        .await?
        .ok_or_else(|| unknown(spec))?;
    Ok(records_out(conn, spec, perm, &[row])
        .await?
        .pop()
        .unwrap_or(Value::Null))
}

async fn list(spec: Spec, rt: Runtime, caller: Caller, p: String, q: Vec<(String, String)>) -> Answer {
    let history = history_param(&q)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    check_reader(spec, &perm)?;
    let sensitive = perm.may_read_sensitive("read:records");
    let view = if history {
        VersionView::All
    } else {
        VersionView::Current
    };
    let mut rows = log::list(&mut tx, spec, perm.profile.id, None, sensitive, view).await?;
    if history {
        rows.sort_by_key(|row| row["status"] != "current");
    }
    let ids: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
        .collect();
    audit(&mut tx, &caller.0, &perm, "read", spec, &ids).await?;
    let items = records_out(&mut tx, spec, &perm, &rows).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({ "items": items }))))
}

async fn read(spec: Spec, rt: Runtime, caller: Caller, p: String, id: String) -> Answer {
    let id = uuid_param(&id)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    check_reader(spec, &perm)?;
    let sensitive = perm.may_read_sensitive("read:records");
    let row = log::get(&mut tx, spec, perm.profile.id, id, sensitive)
        .await?
        .filter(|row| row["status"] != "provisional")
        .ok_or_else(|| unknown(spec))?;
    let mut items = records_out(&mut tx, spec, &perm, &[row]).await?;
    audit(&mut tx, &caller.0, &perm, "read", spec, &[id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(items.pop().unwrap_or(Value::Null))))
}

async fn writer(conn: &mut PgConnection, caller: &Caller, p: &str) -> Result<Permission, ApiError> {
    caller
        .require(conn, p, None, Some("write"))
        .await?
        .own("read:records")
        .ok_or_else(|| ownhealth_core::Error::access_denied("insufficient_scope", "This needs read:records.").into())
}

async fn add(spec: Spec, rt: Runtime, caller: Caller, p: String, body: Result<Json<Value>, JsonRejection>) -> Answer {
    let body = split_body(body_object(body)?, "correction_reason")?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    check_labels(spec, body.labels.as_deref(), &perm)?;
    let opts = WriteOptions::new("person", perm.may_read_sensitive("read:records"));
    let src = manual_src(&caller.0, perm.profile.id);
    let labels = body.labels.unwrap_or_default();
    let committed = log::add(&mut tx, spec, perm.profile.id, &body.fields, &labels, &src, &opts).await?;
    audit(&mut tx, &caller.0, &perm, "write", spec, &[committed.id.to_string()]).await?;
    let out = one_out(&mut tx, spec, &perm, committed.id).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn correct(
    spec: Spec,
    rt: Runtime,
    caller: Caller,
    p: String,
    id: String,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let id = uuid_param(&id)?;
    let body = split_body(body_object(body)?, "correction_reason")?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    log::get(&mut tx, spec, perm.profile.id, id, sensitive)
        .await?
        .ok_or_else(|| unknown(spec))?;
    // Decided from the permission and the request alone, so the refusal says nothing about
    // whether the previous version had a link the writer cannot see.
    if !sensitive && spec.links().any(|(name, _)| body.fields.contains_key(name)) {
        return Err(link_read_only());
    }
    check_labels(spec, body.labels.as_deref(), &perm)?;
    let src = manual_src(&caller.0, perm.profile.id);
    let committed = log::correct(
        &mut tx,
        spec,
        perm.profile.id,
        id,
        &body.fields,
        body.labels.as_deref(),
        &src,
        &WriteOptions::new("person", sensitive),
        body.reason.as_deref().unwrap_or_default(),
    )
    .await?;
    let ids = [id.to_string(), committed.id.to_string()];
    audit(&mut tx, &caller.0, &perm, "correct", spec, &ids).await?;
    let out = one_out(&mut tx, spec, &perm, committed.id).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn retract(
    spec: Spec,
    rt: Runtime,
    caller: Caller,
    p: String,
    id: String,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let id = uuid_param(&id)?;
    let reason = split_body(body_object(body)?, "reason")?
        .reason
        .ok_or_else(|| bad_input("reason: required, and must not be blank."))?;
    let mut tx = rt.pool.begin().await?;
    let perm = writer(&mut tx, &caller, &p).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    log::get(&mut tx, spec, perm.profile.id, id, sensitive)
        .await?
        .ok_or_else(|| unknown(spec))?;
    log::retract(&mut tx, spec, perm.profile.id, id, &reason).await?;
    audit(&mut tx, &caller.0, &perm, "retract", spec, &[id.to_string()]).await?;
    let out = one_out(&mut tx, spec, &perm, id).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(out)))
}
