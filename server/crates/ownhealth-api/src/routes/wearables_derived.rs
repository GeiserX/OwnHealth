use axum::extract::rejection::QueryRejection;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Days, NaiveDate, Utc};
use ownhealth_core::Runtime;
use ownhealth_core::access::lock_own_permission;
use ownhealth_core::audit::AuditEvent;
use ownhealth_core::derived_wearables as dw;
use ownhealth_ingest_structured::wearables as w;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::{ApiError, ApiResult};
use crate::extract::Caller;

type Answer = ApiResult<Json<Value>>;

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/wearables/derived", get(catalog))
        .route(
            "/profiles/{p}/wearables/derived/preview",
            post(preview).layer(DefaultBodyLimit::max(3 * dw::MAX_BYTES as usize)),
        )
        .route(
            "/profiles/{p}/wearables/derived/import",
            post(import).layer(DefaultBodyLimit::max(3 * dw::MAX_BYTES as usize)),
        )
        .route("/profiles/{p}/wearables/derived/{id}", get(series))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    filename: String,
    csv: String,
    checksum: Option<String>,
}

fn invalid_csv(e: dw::CsvIssue) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "daily_csv", e.to_string())
        .with("line", json!(e.line))
        .with("field", json!(e.field))
}

async fn preview(State(rt): State<Runtime>, caller: Caller, Path(p): Path<String>, Json(body): Json<Import>) -> Answer {
    let mut tx = rt.pool.begin().await?;
    let perm = caller
        .require(&mut tx, &p, Some("read:wearables"), Some("import"))
        .await?;
    let perm = perm.own_only();
    dw::require_import(&perm, false)?;
    let ready = dw::parse(body.csv.as_bytes()).map_err(invalid_csv)?;
    dw::require_import(&perm, ready.sensitive)?;
    Ok(Json(json!(ready)))
}

async fn import(State(rt): State<Runtime>, caller: Caller, Path(p): Path<String>, Json(body): Json<Import>) -> Answer {
    // Check the permission on a transaction of its own and let its connection go: the import stages
    // the original on one connection and decides on another, never holding both
    // ([`dw::import`] checks again under lock).
    let perm = {
        let mut tx = rt.pool.begin().await?;
        let permission = caller
            .require(&mut tx, &p, Some("read:wearables"), Some("import"))
            .await?;
        let perm = lock_own_permission(&mut tx, &caller.0, permission.profile.id).await?;
        tx.commit().await?;
        perm
    };
    let data = body.csv.as_bytes();
    let ready = dw::parse(data).map_err(invalid_csv)?;
    if body.checksum.as_deref() != Some(&ready.checksum) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "daily_preview",
            "Preview this file before saving.",
        ));
    }
    dw::require_import(&perm, ready.sensitive)?;
    let mut event = AuditEvent::new(caller.0.actor_kind(), "ui", "import");
    event.actor_id = caller.0.user_id;
    event.profile_id = Some(perm.profile.id);
    event.resource_type = Some("wearable_derivation".into());
    let file = dw::CsvFile {
        filename: &body.filename,
        bytes: data,
        preview: &ready,
    };
    let id = dw::import(&rt.pool, &rt.blobs, &caller.0, perm.profile.id, file, event).await?;
    Ok(Json(json!({"id": id})))
}

async fn catalog(State(rt): State<Runtime>, caller: Caller, Path(p): Path<String>) -> Answer {
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:wearables"), None).await?;
    let mut catalog = Vec::new();
    for d in dw::derivations(&mut tx, &perm, None).await? {
        let mut item = json!(d);
        item["series"] = json!(dw::series_keys(&mut tx, d.id).await?);
        catalog.push(item);
    }
    super::audit(&mut tx, &caller.0, &perm, "wearables.derived_list", Vec::new()).await?;
    tx.commit().await?;
    Ok(Json(json!(catalog)))
}

#[derive(Deserialize)]
struct Select {
    metric: String,
    statistic: String,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    device: Option<i16>,
    device_metric: Option<String>,
}

async fn series(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    query: Result<Query<Select>, QueryRejection>,
) -> Answer {
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:wearables"), None).await?;
    let id = Uuid::parse_str(&id).map_err(|_| dw::unavailable())?;
    let Query(q) = query.map_err(|err| ApiError::new(StatusCode::BAD_REQUEST, "bad_input", err.body_text()))?;
    let d = dw::derivations(&mut tx, &perm, Some(id))
        .await?
        .pop()
        .ok_or_else(dw::unavailable)?;
    let to = q.to.unwrap_or_else(|| dw::local_today(&d.method.timezone, Utc::now()));
    let from = q
        .from
        .unwrap_or_else(|| to.checked_sub_days(Days::new(365)).unwrap_or(to));
    if from > to || (to - from).num_days() >= 366 {
        return Err(super::bad_input("Choose up to 366 local dates."));
    }
    if !dw::series_keys(&mut tx, d.id)
        .await?
        .iter()
        .any(|s| s.metric == q.metric && s.statistic == q.statistic)
    {
        return Err(dw::unavailable().into());
    }
    let items = dw::series(&mut tx, d.id, &q.metric, &q.statistic, from, to, None).await?;
    let device = if let Some(source) = q.device {
        let device_metric = q.device_metric.as_deref().unwrap_or(&q.metric);
        let comparable = device_metric == q.metric
            || matches!(
                (q.metric.as_str(), device_metric),
                ("hrv_rmssd", "hrv_sdnn") | ("hrv_sdnn", "hrv_rmssd")
            );
        if !comparable {
            return Err(super::bad_input(
                "Choose the same measurement or another heart-rate variability method.",
            ));
        }
        w::device_days(&mut tx, perm.profile.id, device_metric, from, to, source).await?
            .into_iter()
            .map(|p| json!({
                "date": p.t.date_naive(),
                "value": match q.statistic.as_str() {
                    "mean" => p.mean, "median" => p.median, "sum" if w::metric(device_metric).agg == "sum" => p.value,
                    _ => None
                }
            }))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    super::audit(
        &mut tx,
        &caller.0,
        &perm,
        "wearables.derived_series",
        vec![d.id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "items": items, "device": device })))
}
