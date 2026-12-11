//! Genome deliveries: what a lab delivered, its files and their integrity, and the datasets it led to
//! (`ownhealth_genome::delivery`).
//!
//! ```text
//! GET  /api/profiles/{p}/genome/deliveries                 read:genome
//! POST /api/profiles/{p}/genome/deliveries/review {manifest}                       owner, step-up
//! POST /api/profiles/{p}/genome/deliveries {manifest, dataset_ids}                  owner, step-up
//! POST /api/profiles/{p}/genome/deliveries/{id}/verify                              owner
//! POST /api/profiles/{p}/genome/deliveries/{id}/retract {reason}                    owner, step-up
//! ```
//!
//! "Owner" is the profile's owner, or a guardian while the profile is a minor's, never a token. The
//! list applies the caller's genome gate to each file ([`asset_withheld`]) and counts what it holds
//! back. No answer carries the path of a file stored outside OwnHealth: only the root's name. Every
//! call writes one audit row with identifiers only.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use ownhealth_auth::sessions;
use ownhealth_core::access::{Permission, Principal, PrincipalKind, majority};
use ownhealth_core::audit::write_audit;
use ownhealth_core::{Error, Runtime};
use ownhealth_genome::delivery::{self as gd, catalogue, delivery_json};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{event, gate, today};
use crate::extract::Caller;
use crate::routes::auth::{Body, R, detail, ok};

const STEP_UP_SECONDS: i64 = 300;
const MAX_MANIFEST_BYTES: usize = 2 << 20;

/// Owner, or guardian of a minor; never a token.
async fn manager(conn: &mut PgConnection, principal: &Principal, perm: &Permission) -> ownhealth_core::Result<bool> {
    if principal.kind == PrincipalKind::Token {
        return Ok(false);
    }
    let aom = majority(&mut *conn, perm.profile.household_id).await?;
    Ok(perm.role == "owner" || (perm.role == "guardian" && perm.profile.is_minor(today(), aom)))
}

async fn require_manager(conn: &mut PgConnection, principal: &Principal, p: &str, step_up: bool) -> R<Permission> {
    if principal.kind == PrincipalKind::Token {
        return Err(Error::access_denied(
            "forbidden",
            "Genome deliveries change only in the app, never with a token.",
        )
        .into());
    }
    let perm = Caller(principal.clone())
        .require(&mut *conn, p, Some("read:genome"), None)
        .await?;
    if !manager(&mut *conn, principal, &perm).await? {
        return Err(Error::access_denied("forbidden", "Only the profile's owner records genome deliveries.").into());
    }
    if step_up {
        sessions::require_step_up(&mut *conn, principal, STEP_UP_SECONDS).await?;
    }
    Ok(perm)
}

/// `GET /profiles/{p}/genome/deliveries` for one principal.
pub async fn list(rt: &Runtime, principal: &Principal, p: &str) -> R<Value> {
    let mut tx = rt.pool.begin().await?;
    let perm = Caller(principal.clone())
        .require(&mut tx, p, Some("read:genome"), None)
        .await?;
    let gate = gate(rt, &mut tx, &perm, principal).await?;
    let found = catalogue(&mut tx, perm.profile.id, &gate, None).await?;
    let can_manage = manager(&mut tx, principal, &perm).await?;
    let mut e = event(principal, &perm, "read", "GET /api/profiles/{p}/genome/deliveries");
    e.resource_type = Some("genome_asset".into());
    e.resource_ids = Some(
        found
            .deliveries
            .iter()
            .flat_map(|d| d.assets.iter().map(|a| a.id.to_string()))
            .collect(),
    );
    e.src_ids = Some(found.deliveries.iter().map(|d| d.row.src_id.clone()).collect());
    e.rows_out = i32::try_from(found.deliveries.len()).ok();
    e.withheld = Some(json!(found.withheld));
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    let roots: Vec<&str> = if can_manage {
        rt.settings.genome_roots.iter().map(|(n, _)| n.as_str()).collect()
    } else {
        Vec::new()
    };
    Ok(json!({
        "deliveries": found.deliveries.iter().map(delivery_json).collect::<Vec<_>>(),
        "withheld": found.withheld,
        "can_manage": can_manage,
        "roots": roots,
    }))
}

fn manifest_bytes(body: &Map<String, Value>) -> R<Vec<u8>> {
    let bytes = match body.get("manifest") {
        Some(Value::String(text)) => text.as_bytes().to_vec(),
        Some(v @ Value::Object(_)) => serde_json::to_vec(v).map_err(Error::from)?,
        _ => {
            return Err(detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "bad_input",
                "manifest is the genome delivery manifest, as JSON text or an object",
            ));
        }
    };
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(detail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "A genome delivery manifest is at most 2 MB.",
        ));
    }
    Ok(bytes)
}

/// `POST /profiles/{p}/genome/deliveries/review`: what an import would record, nothing written.
pub async fn review(rt: &Runtime, principal: &Principal, p: &str, body: &Map<String, Value>) -> R<Value> {
    let bytes = manifest_bytes(body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = require_manager(&mut tx, principal, p, true).await?;
    let review = gd::review_manifest(&mut tx, &rt.settings.genome_roots, perm.profile.id, &bytes).await?;
    let mut e = event(
        principal,
        &perm,
        "read",
        "POST /api/profiles/{p}/genome/deliveries/review",
    );
    e.resource_type = Some("genome_delivery".into());
    e.rows_out = i32::try_from(review.files.len()).ok();
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    let mut out = serde_json::to_value(&review).map_err(Error::from)?;
    out["profile"] = json!({"slug": perm.profile.slug, "display_name": perm.profile.display_name});
    Ok(out)
}

fn dataset_ids(body: &Map<String, Value>) -> R<Vec<Uuid>> {
    let bad = || {
        detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad_input",
            "dataset_ids is a list of genome dataset ids",
        )
    };
    match body.get("dataset_ids") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(ids)) => ids
            .iter()
            .map(|v| v.as_str().and_then(|s| Uuid::parse_str(s).ok()).ok_or_else(bad))
            .collect(),
        Some(_) => Err(bad()),
    }
}

/// `POST /profiles/{p}/genome/deliveries`: import a manifest; 201 with the new delivery.
pub async fn import(rt: &Runtime, principal: &Principal, p: &str, body: &Map<String, Value>) -> R<Value> {
    let bytes = manifest_bytes(body)?;
    let datasets = dataset_ids(body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = require_manager(&mut tx, principal, p, true).await?;
    let id = gd::import_manifest(
        &mut tx,
        &rt.settings.genome_roots,
        perm.profile.id,
        &bytes,
        &datasets,
        principal.user_id,
    )
    .await?;
    let mut e = event(principal, &perm, "import", "POST /api/profiles/{p}/genome/deliveries");
    e.resource_type = Some("genome_delivery".into());
    e.resource_ids = Some(vec![id.to_string()]);
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    Ok(json!({"id": id}))
}

/// `POST /profiles/{p}/genome/deliveries/{id}/verify`: queue an integrity check of every file of the
/// delivery that OwnHealth can reach.
pub async fn verify(rt: &Runtime, principal: &Principal, p: &str, id: Uuid) -> R<Value> {
    let mut tx = rt.pool.begin().await?;
    let perm = require_manager(&mut tx, principal, p, false).await?;
    gd::lock_current(&mut tx, perm.profile.id, id).await?;
    let assets: Vec<Uuid> = sqlx::query_scalar(
        "select id from genome_asset where delivery_id = $1 and profile_id = $2 and status = 'current' \
         and storage <> 'unavailable' order by recorded_at, id",
    )
    .bind(id)
    .bind(perm.profile.id)
    .fetch_all(&mut *tx)
    .await?;
    let mut queued = 0;
    for a in &assets {
        if gd::queue_verify(&mut tx, perm.profile.id, *a).await? {
            queued += 1;
        }
    }
    let mut e = event(
        principal,
        &perm,
        "verify",
        "POST /api/profiles/{p}/genome/deliveries/{id}/verify",
    );
    e.resource_type = Some("genome_asset".into());
    e.resource_ids = Some(assets.iter().map(Uuid::to_string).collect());
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    Ok(json!({"files": assets.len(), "queued": queued}))
}

/// `POST /profiles/{p}/genome/deliveries/{id}/retract {reason}`.
pub async fn retract(rt: &Runtime, principal: &Principal, p: &str, id: Uuid, body: &Map<String, Value>) -> R<Value> {
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty() && r.chars().count() <= 500)
        .ok_or_else(|| {
            detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "bad_input",
                "reason is 1 to 500 characters",
            )
        })?
        .to_string();
    let mut tx = rt.pool.begin().await?;
    let perm = require_manager(&mut tx, principal, p, true).await?;
    let row = gd::lock_current(&mut tx, perm.profile.id, id).await?;
    gd::retract_delivery(&mut tx, perm.profile.id, row.id, &reason).await?;
    let mut e = event(
        principal,
        &perm,
        "retract",
        "POST /api/profiles/{p}/genome/deliveries/{id}/retract",
    );
    e.resource_type = Some("genome_delivery".into());
    e.resource_ids = Some(vec![id.to_string()]);
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    Ok(json!({"id": id, "status": "retracted"}))
}

fn delivery_id(raw: &str) -> R<Uuid> {
    Uuid::parse_str(raw).map_err(|_| detail(StatusCode::NOT_FOUND, "unknown", "No such genome delivery."))
}

async fn get_list(State(rt): State<Runtime>, Caller(c): Caller, Path(p): Path<String>) -> R {
    ok(list(&rt, &c, &p).await?)
}

async fn post_review(
    State(rt): State<Runtime>,
    Caller(c): Caller,
    Path(p): Path<String>,
    Body(body): Body<Map<String, Value>>,
) -> R {
    ok(review(&rt, &c, &p, &body).await?)
}

async fn post_import(
    State(rt): State<Runtime>,
    Caller(c): Caller,
    Path(p): Path<String>,
    Body(body): Body<Map<String, Value>>,
) -> R {
    let out = import(&rt, &c, &p, &body).await?;
    Ok((StatusCode::CREATED, axum::Json(out)).into_response())
}

async fn post_verify(State(rt): State<Runtime>, Caller(c): Caller, Path((p, id)): Path<(String, String)>) -> R {
    ok(verify(&rt, &c, &p, delivery_id(&id)?).await?)
}

async fn post_retract(
    State(rt): State<Runtime>,
    Caller(c): Caller,
    Path((p, id)): Path<(String, String)>,
    Body(body): Body<Map<String, Value>>,
) -> R {
    ok(retract(&rt, &c, &p, delivery_id(&id)?, &body).await?)
}

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/genome/deliveries", get(get_list).post(post_import))
        .route("/profiles/{p}/genome/deliveries/review", post(post_review))
        .route("/profiles/{p}/genome/deliveries/{id}/verify", post(post_verify))
        .route("/profiles/{p}/genome/deliveries/{id}/retract", post(post_retract))
}
