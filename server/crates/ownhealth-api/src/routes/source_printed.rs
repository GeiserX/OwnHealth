//! What is printed on file behind one citation, for a person who checks an answer that cites it.
//!
//! ```text
//! GET /api/sources/{src_id}/printed    the printed value, unit and date, and what became of them
//! ```
//!
//! The request carries the source id and nothing else. The page compares in the browser, so the value
//! a person was given never reaches the server. Every source the caller cannot open gets one answer,
//! whatever the reason: no such id, a badly formed id, another profile, a missing scope or a
//! sensitive record. `GET /api/sources/{src_id}` names a missing scope; this route does not.

use std::collections::HashSet;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use ownhealth_core::Runtime;
use ownhealth_core::audit::{AuditEvent, write_audit_at};
use ownhealth_core::citation_state::{SourceState, source_states};
use ownhealth_core::observations::Observation;
use ownhealth_core::provenance::resolve_src;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::auth::R;
use super::core::{unknown_source, visible_sources_recorded};

pub fn router() -> Router<Runtime> {
    Router::new().route("/sources/{src_id}/printed", get(printed))
}

/// The results a source stands behind. A re-derived result can keep its source, so the source then
/// has two versions of one result: only the last of them counts.
async fn cited_results(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<Vec<Observation>> {
    let mut rows: Vec<Observation> =
        sqlx::query_as("select * from observation where id = any($1) order by recorded_at, id")
            .bind(ids)
            .fetch_all(conn)
            .await?;
    let replaced: HashSet<Uuid> = rows.iter().filter_map(|r| r.supersedes).collect();
    rows.retain(|r| !replaced.contains(&r.id));
    Ok(rows)
}

/// Every later version of the results `ids`: a source can also stand behind other results.
async fn later_versions(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<Vec<Observation>> {
    sqlx::query_as(
        "with recursive later(id, profile_id) as (
           select n.id, n.profile_id from observation o
           join observation n on n.supersedes = o.id and n.profile_id = o.profile_id
           where o.id = any($1)
           union
           select n.id, n.profile_id from later l
           join observation n on n.supersedes = l.id and n.profile_id = l.profile_id)
         select * from observation where id in (select id from later) order by recorded_at, id",
    )
    .bind(ids)
    .fetch_all(conn)
    .await
}

/// One result as printed. `at` is there only when the time and its offset are on file.
fn shown(r: &Observation) -> Map<String, Value> {
    let at = r
        .effective_at_with_offset()
        .map(|at| at.to_rfc3339_opts(SecondsFormat::AutoSi, false));
    Map::from_iter([
        ("name".into(), json!(r.printed_name)),
        ("value".into(), json!(r.printed_value)),
        ("unit".into(), json!(r.printed_unit)),
        ("date".into(), json!(r.local_date())),
        ("date_precision".into(), json!(r.precision())),
        ("at".into(), json!(at)),
    ])
}

async fn printed(
    State(rt): State<Runtime>,
    caller: crate::Caller,
    src_id: Result<Path<String>, PathRejection>,
) -> R<Json<Value>> {
    // an id that is not even text is as unknown as one that never existed
    let Ok(Path(src_id)) = src_id else {
        return Err(unknown_source());
    };
    let principal = &caller.0;
    let mut tx = rt.pool.begin().await?;
    // The source, its newer versions and their access are read on one snapshot.
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let read_at: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    if !visible_sources_recorded(&mut tx, principal, &[&src_id])
        .await?
        .contains(&src_id)
    {
        return Err(unknown_source());
    }
    let Some(source) = resolve_src(&mut tx, &src_id).await? else {
        return Err(unknown_source());
    };
    let ids: Vec<Uuid> = source
        .facts
        .iter()
        .filter(|f| f.get("table").and_then(Value::as_str) == Some("observation"))
        .filter_map(|f| {
            f.get("id")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
        })
        .collect();
    let cited = cited_results(&mut tx, &ids).await?;

    // A newer version can lie behind a gate that the cited one does not. The answer then stays that of
    // a correction with nothing to open, also after the hidden version is withdrawn.
    let known = if cited.is_empty() {
        None
    } else {
        source_states(&mut tx, &[&src_id]).await?.remove(&src_id)
    };
    let by: Vec<&str> = match &known {
        Some(SourceState::Corrected { by } | SourceState::Withdrawn { by }) => by.iter().map(String::as_str).collect(),
        _ => Vec::new(),
    };
    let open = visible_sources_recorded(&mut tx, principal, &by).await?;
    let mut in_use = Vec::new();
    let state = match &known {
        None | Some(SourceState::NoRecord) => None,
        Some(SourceState::Unchanged) => Some("unchanged"),
        Some(SourceState::Withdrawn { by }) if by.iter().all(|id| open.contains(id)) => Some("withdrawn"),
        Some(SourceState::Withdrawn { .. }) => Some("corrected"),
        Some(SourceState::Corrected { .. }) => {
            if !open.is_empty() {
                in_use = later_versions(&mut tx, &ids).await?;
                in_use.retain(|r| r.status == "current" && open.contains(&r.src_id));
            }
            Some("corrected")
        }
    };

    let mut audit = AuditEvent::new(principal.actor_kind(), "ui", "read");
    audit.actor_id = principal.user_id;
    audit.token_id = principal.token_id;
    audit.tool = Some("GET /api/sources/{src_id}/printed".into());
    audit.profile_id = source.profile_id;
    audit.resource_type = Some("src".into());
    let mut read = vec![src_id];
    read.extend(in_use.iter().map(|r| r.src_id.clone()));
    audit.src_ids = Some(read);
    tx.commit().await?;
    // The audit chain links entries in a read committed transaction.
    let mut audit_tx = rt.pool.begin().await?;
    write_audit_at(&mut audit_tx, &audit, Some(read_at)).await?;
    audit_tx.commit().await?;

    let in_use: Vec<Value> = in_use
        .iter()
        .map(|r| {
            let mut out = shown(r);
            out.insert("src_id".into(), json!(r.src_id));
            Value::Object(out)
        })
        .collect();
    Ok(Json(json!({
        "state": state,
        "printed": cited.iter().map(shown).collect::<Vec<_>>(),
        "in_use": in_use,
    })))
}
