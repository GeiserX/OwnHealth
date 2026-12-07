//! Withdraw everything one document brought in, for a retraction or a move to another profile
//! (`ingest/retract.py`).
//!
//! A document reaches the current view three ways: observations carry `document_id`; records,
//! encounters, notes and genome findings link through their `src.document_id`; wearable samples carry
//! `document_id` (0200); child documents (an export's ECGs) carry `flags.parent_document` and are
//! retracted with it. The facts are retracted (kept, out of the current view); samples have no
//! lifecycle, so they are deleted and the rollups they fed rebuilt. The document's import flags are
//! cleared, so importing it again runs the import instead of returning the old summary.
//!
//! Samples another still-active export also holds belong to whichever export brought them first
//! (Apple Health, CGM and Garmin exports) or last (Gadgetbridge, whose exports are cumulative); they
//! leave with that one. A retracted Gadgetbridge, CGM or Garmin export queues the profile's other
//! active exports of its kind for import again, so what they hold comes back.

use std::collections::{BTreeMap, BTreeSet};

use futures::future::BoxFuture;
use ownhealth_core::Result;
use ownhealth_core::lifecycle::{self, LIFECYCLE_TABLES};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use uuid::Uuid;

use crate::wearables::{self, STAGED_SAMPLES, StagingAccess};

/// Returns `{"observations": [ids], "records": {table: [ids]}, "wearable_samples": n, "documents": [ids]}`.
/// `documents` are the child documents the import created (an Apple Health export's ECGs), retracted
/// with it.
pub fn retract_document_facts<'c>(
    conn: &'c mut PgConnection,
    document_id: Uuid,
    reason: &'c str,
) -> BoxFuture<'c, Result<Value>> {
    Box::pin(async move {
        // Wait for a running CGM or Garmin import so its readings are retracted too. The plan locks
        // the documents it brought in with it (a child can sit on another profile once it moved), each
        // profile in its order.
        let locked = ownhealth_core::review_locks::lock_document_for_change(&mut *conn, document_id, None).await?;
        retract_locked_document_facts(conn, document_id, reason, &locked.tree).await
    })
}

/// [`retract_document_facts`] for a caller that already locked the document's change
/// (`review_locks::lock_document_for_change` or `lock_document_for_retraction`): `tree` is what those
/// locked. Only children in it are retracted: one that became active after the locks were taken is not
/// locked, and stays as it is.
pub fn retract_locked_document_facts<'c>(
    conn: &'c mut PgConnection,
    document_id: Uuid,
    reason: &'c str,
    tree: &'c BTreeMap<Uuid, Vec<Uuid>>,
) -> BoxFuture<'c, Result<Value>> {
    Box::pin(async move {
        let locked = tree.get(&document_id).cloned().unwrap_or_default();
        let mut observations: Vec<Value> = Vec::new();
        let mut records = Map::new();
        let children: Vec<Uuid> = sqlx::query_scalar(
            "update document set status = 'retracted', status_reason = $2 where flags->>'parent_document' = $1 \
             and status = 'active' and id = any($3) returning id",
        )
        .bind(document_id.to_string())
        .bind(reason)
        .bind(&locked)
        .fetch_all(&mut *conn)
        .await?;
        for child in &children {
            retract_locked_document_facts(&mut *conn, *child, reason, tree).await?;
        }
        let mut tables: Vec<&str> = LIFECYCLE_TABLES.to_vec();
        tables.sort_unstable();
        for table in tables {
            let direct = if table == "observation" {
                " or f.document_id = $1"
            } else {
                ""
            };
            // A shared ancestor's descendant link belongs to the people who share it, never to a file.
            let shared_fence = if table == ownhealth_core::family::TABLE {
                " and f.ancestor_id is null"
            } else {
                ""
            };
            let sql = format!(
                "select f.id from {table} f left join src s on s.id = f.src_id \
                 where (s.document_id = $1{direct}) and f.status in ('current', 'provisional'){shared_fence} order by f.id"
            );
            let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql.as_str()))
                .bind(document_id)
                .fetch_all(&mut *conn)
                .await?;
            for id in &ids {
                lifecycle::retract(&mut *conn, table, *id, reason).await?;
            }
            let ids: Vec<Value> = ids.iter().map(|i| json!(i.to_string())).collect();
            if table == "observation" {
                observations = ids;
            } else if !ids.is_empty() {
                records.insert(table.to_string(), Value::Array(ids));
            }
        }
        let mut samples = conn.begin().await?;
        let mut gone: Vec<(Uuid, String, i16)> = sqlx::query_as(
            "delete from wearable_sample where document_id = $1 returning profile_id, metric, source_id",
        )
        .bind(document_id)
        .fetch_all(&mut *samples)
        .await?;
        // The live DELETE holds the parent's lock, so staging cannot disappear between this
        // privilege check and the DELETE. Both kinds of samples can feed the same rollup.
        match wearables::staging_access(&mut samples, true).await? {
            StagingAccess::Absent => {}
            StagingAccess::Usable => {
                let staged: Vec<(Uuid, String, i16)> = sqlx::query_as(AssertSqlSafe(format!(
                    "delete from {STAGED_SAMPLES} where document_id = $1 returning profile_id, metric, source_id"
                )))
                .bind(document_id)
                .fetch_all(&mut *samples)
                .await?;
                gone.extend(staged);
            }
            StagingAccess::Denied => {
                return Err(ownhealth_core::Error::PartitionState(format!(
                    "cannot retract wearable samples without SELECT and DELETE on {STAGED_SAMPLES}"
                )));
            }
        }
        let mut touched: BTreeMap<Uuid, (BTreeSet<String>, BTreeSet<i16>)> = BTreeMap::new();
        for (p, metric, source) in &gone {
            let e = touched.entry(*p).or_default();
            e.0.insert(metric.clone());
            e.1.insert(*source);
        }
        for (profile_id, (metrics, sources)) in touched {
            let metrics: Vec<String> = metrics.into_iter().collect();
            let sources: Vec<i16> = sources.into_iter().collect();
            wearables::recompute_rollups(&mut samples, profile_id, Some(&metrics), Some(&sources)).await?;
        }
        samples.commit().await?;
        sqlx::query("update document set flags = flags - 'import' - 'apple_health' - 'fhir_issuer' where id = $1")
            .bind(document_id)
            .execute(&mut *conn)
            .await?;
        if !gone.is_empty() {
            reimport_cumulative(&mut *conn, document_id).await?;
        }
        Ok(json!({
            "observations": observations,
            "records": records,
            "wearable_samples": gone.len(),
            "documents": children.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
        }))
    })
}

/// The upload kinds whose other exports are imported again when one is retracted, with the flag their
/// import writes: Gadgetbridge (samples adopted with `Conflict::Adopt`), the LibreView and Clarity
/// CSV exports (one job for both; readings kept by the first file with `Conflict::Keep`) and Garmin,
/// Strava and Fitbit Takeout account exports (readings kept by the first export, from the readings
/// document each one stores).
const REIMPORTED: [(&str, &str); 5] = [
    ("gadgetbridge_db", "gadgetbridge"),
    ("libreview_csv", "cgm_csv"),
    ("garmin_zip", "garmin"),
    ("strava_zip", "strava"),
    ("fitbit_takeout", "fitbit_takeout"),
];

/// The exports of the same kind and profile that are still active are imported again, so the samples
/// the retracted export held in their place come back with them.
async fn reimport_cumulative(conn: &mut PgConnection, document_id: Uuid) -> Result<()> {
    for (kind, flag) in REIMPORTED {
        reimport_kind(&mut *conn, document_id, kind, flag).await?;
    }
    Ok(())
}

/// Queue the profile's other active exports of `kind` (those whose flags hold `flag`) for import again,
/// with their import summary cleared. A CGM export also calls it when its own readings are replaced.
/// A CGM export keeps `cgm_csv` from its first import on, so one whose last run again died (its
/// summary still cleared) is queued too; a Gadgetbridge export needs its summary.
pub async fn reimport_kind(conn: &mut PgConnection, document_id: Uuid, kind: &str, flag: &str) -> Result<()> {
    let Some(job) = ownhealth_core::documents::job_kind(kind) else {
        return Ok(());
    };
    let mime = ownhealth_core::documents::stored_mime(kind).unwrap_or_default();
    let others: Vec<Uuid> = sqlx::query_scalar(
        "update document o set flags = o.flags - 'import' from document d where d.id = $1 and d.mime = $2 \
         and o.mime = $2 and o.profile_id = d.profile_id and o.id <> d.id and o.status = 'active' \
         and o.flags ? $3 and (o.flags ? 'import' or $3 = 'cgm_csv') returning o.id",
    )
    .bind(document_id)
    .bind(mime)
    .bind(flag)
    .fetch_all(&mut *conn)
    .await?;
    for id in others {
        let payload = json!({"document_id": id.to_string()});
        queue_after(&mut *conn, job, &format!("{job}:reimport:{id}"), &payload).await?;
    }
    Ok(())
}

/// Queue `job` with `payload` under the dedupe key `base`, to run after this transaction. A job still
/// queued under it is enough: it starts after this transaction removed its samples, so its writes see
/// that. A job under it that is running may have written before (its work commits before it is marked
/// done), so one more run is queued after the newest of them, under a key no other job holds. Returns
/// the new job's id; None when a queued one is enough. A move queues its run again for the new owner
/// this way too.
pub async fn queue_after(conn: &mut PgConnection, job: &str, base: &str, payload: &Value) -> Result<Option<i64>> {
    use ownhealth_core::jobs::{EnqueueOptions, enqueue};
    // a job that finishes between the look and the enqueue frees its key, so look again
    for _ in 0..3 {
        let held: Option<(String, i64)> = sqlx::query_as(
            "select state, id from job where (dedupe_key = $1 or starts_with(dedupe_key, $1 || ':after:')) \
             and state in ('queued', 'running') order by state = 'queued' desc, id desc limit 1",
        )
        .bind(base)
        .fetch_optional(&mut *conn)
        .await?;
        let key = match held {
            Some((state, _)) if state == "queued" => return Ok(None),
            Some((_, running)) => format!("{base}:after:{running}"),
            None => base.to_string(),
        };
        if let Some(id) = enqueue(&mut *conn, job, payload, EnqueueOptions::dedupe(&key)).await? {
            return Ok(Some(id));
        }
    }
    let why = std::io::Error::other(format!("could not queue {job} under {base}"));
    Err(ownhealth_core::Error::Other(why.into()))
}

pub use ownhealth_core::documents::lock_exports;
pub use ownhealth_core::review_locks::imports_family_members;

/// Lock the owner, any export advisory key, and the document before retracting its facts.
pub async fn lock_export_of(conn: &mut PgConnection, document_id: Uuid) -> Result<()> {
    ownhealth_core::review_locks::lock_document_for_change(conn, document_id, None).await?;
    Ok(())
}
