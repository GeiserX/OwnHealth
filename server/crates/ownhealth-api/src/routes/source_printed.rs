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
//!
//! A source can stand behind several results. Each one in `printed` has its own `state`: `unchanged`,
//! `corrected` or `withdrawn`. Each one in `in_use` says in `replaces` which of them it came after, as an
//! index in `printed`. The `state` beside them is that of the source as a whole: `corrected` when one
//! result was corrected, else `withdrawn` when one was withdrawn.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::iter::successors;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use ownhealth_core::Runtime;
use ownhealth_core::audit::{AuditEvent, write_audit_at};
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

/// The results a source printed, among the results `ids` that it stands behind. Two rules, for the versions of one result:
///
/// - A re-derived result can keep its source. Only the last version with one and the same source counts, also when a
///   version with another source came between them. That one is not told: the answer is the same as without it.
/// - A page of a clinical archive stays linked to the result that it confirms, so a correction takes the link over. The
///   page did not print the corrected value: only the source of the earliest version in `ids` counts.
async fn cited_results(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<Vec<Observation>> {
    let mut rows: Vec<Observation> =
        sqlx::query_as("select * from observation where id = any($1) order by recorded_at, id")
            .bind(ids)
            .fetch_all(&mut *conn)
            .await?;
    // each version, and the one right before it, back to the first
    let before: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "with recursive line(id, supersedes) as (
           select id, supersedes from observation where id = any($1)
           union
           select o.id, o.supersedes from line join observation o on o.id = line.supersedes)
         select id, supersedes from line where supersedes is not null",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    let before: HashMap<Uuid, Uuid> = before.into_iter().collect();
    let listed: HashMap<Uuid, &str> = rows.iter().map(|r| (r.id, r.src_id.as_str())).collect();
    let mut left_out = HashSet::new();
    for r in &rows {
        let mut first = r.src_id.as_str();
        for old in successors(before.get(&r.id), |id| before.get(*id)) {
            if let Some(&src) = listed.get(old) {
                if src == r.src_id {
                    left_out.insert(*old);
                }
                first = src;
            }
        }
        if first != r.src_id {
            left_out.insert(r.id);
        }
    }
    rows.retain(|r| !left_out.contains(&r.id));
    Ok(rows)
}

/// The version that counts now of a result that was replaced.
#[derive(sqlx::FromRow)]
struct Newest {
    /// The replaced result.
    root: Uuid,
    #[sqlx(flatten)]
    row: Observation,
}

/// The last version after each replaced result of `ids`. As in `citation_state`, a version that still
/// waits for review replaced nothing yet.
async fn newest_versions(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<Vec<Newest>> {
    sqlx::query_as(
        "with recursive chain(root, id, profile_id, step) as (
           select o.id, n.id, n.profile_id, 1 from observation o
           join observation n on n.supersedes = o.id and n.profile_id = o.profile_id
           where o.id = any($1) and o.status = 'superseded' and n.status <> 'provisional'
           union all
           select c.root, n.id, n.profile_id, c.step + 1 from chain c
           join observation n on n.supersedes = c.id and n.profile_id = c.profile_id
           where n.status <> 'provisional')
         select newest.root, o.*
         from (select distinct on (root) root, id from chain order by root, step desc, id) newest
         join observation o on o.id = newest.id
         order by o.recorded_at, o.id",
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

    // The state is that of the printed results alone. The source can also stand behind another record,
    // such as a diagnosis, and a change of that one is no change of the value.
    let mut newest = newest_versions(&mut tx, &cited.iter().map(|r| r.id).collect::<Vec<_>>()).await?;
    let by: BTreeSet<&str> = newest.iter().map(|n| n.row.src_id.as_str()).collect();
    let by: Vec<&str> = by.into_iter().collect();
    let open = visible_sources_recorded(&mut tx, principal, &by).await?;
    let after: HashMap<Uuid, &Observation> = newest.iter().map(|n| (n.root, &n.row)).collect();
    // the withdrawn newer versions that a state tells of
    let mut withdrawn_by = BTreeSet::new();
    let mut states = Vec::with_capacity(cited.len());
    for r in &cited {
        states.push(match r.status.as_str() {
            "retracted" => "withdrawn",
            "superseded" => match after.get(&r.id) {
                // A newer version can lie behind a gate that the cited one does not. The answer then
                // stays that of a correction with nothing to open, also after that version is withdrawn.
                Some(n) if n.status == "retracted" && open.contains(&n.src_id) => {
                    withdrawn_by.insert(n.src_id.clone());
                    "withdrawn"
                }
                _ => "corrected",
            },
            _ => "unchanged",
        });
    }
    let state = ["corrected", "withdrawn", "unchanged"]
        .into_iter()
        .find(|state| states.contains(state));
    newest.retain(|n| n.row.status == "current" && open.contains(&n.row.src_id));

    let mut audit = AuditEvent::new(principal.actor_kind(), "ui", "read");
    audit.actor_id = principal.user_id;
    audit.token_id = principal.token_id;
    audit.tool = Some("GET /api/sources/{src_id}/printed".into());
    audit.profile_id = source.profile_id;
    audit.resource_type = Some("src".into());
    let mut read = vec![src_id];
    read.extend(newest.iter().map(|n| n.row.src_id.clone()));
    read.extend(withdrawn_by);
    audit.src_ids = Some(read);
    tx.commit().await?;
    // The audit chain links entries in a read committed transaction.
    let mut audit_tx = rt.pool.begin().await?;
    write_audit_at(&mut audit_tx, &audit, Some(read_at)).await?;
    audit_tx.commit().await?;

    let printed: Vec<Value> = cited
        .iter()
        .zip(&states)
        .map(|(r, state)| {
            let mut out = shown(r);
            out.insert("state".into(), json!(state));
            Value::Object(out)
        })
        .collect();
    let in_use: Vec<Value> = newest
        .iter()
        .map(|n| {
            let mut out = shown(&n.row);
            out.insert("src_id".into(), json!(n.row.src_id));
            out.insert("replaces".into(), json!(cited.iter().position(|r| r.id == n.root)));
            Value::Object(out)
        })
        .collect();
    Ok(Json(json!({
        "state": state,
        "printed": printed,
        "in_use": in_use,
    })))
}
