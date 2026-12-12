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

/// A cycle version keeps its original source forever. When that file leaves, a live link can
/// still support the version. Check linked versions too, in case this was their last live file.
async fn retract_cycle_rows(
    conn: &mut PgConnection,
    doc: Uuid,
    reason: &str,
    records: &mut Map<String, Value>,
) -> Result<()> {
    // A cycle import holds its profile's period lock from its plan to its commit. Taking it here
    // first means a withdrawal either lands before an import plans, which then sees the file gone,
    // or waits until the import commits: an import never writes a plan whose source left meanwhile.
    let profile: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
    if let Some(profile) = profile {
        ownhealth_core::cycle_history::lock_profile_periods(&mut *conn, profile).await?;
    }
    for (table, column, date, kind, code) in [
        (
            "cycle_entry",
            "entry_id",
            "f.entry_date::text",
            "day",
            "cycle_replaced_day",
        ),
        (
            "cycle_interval",
            "interval_id",
            "case f.start_precision when 'year' then to_char(f.start_on, 'YYYY') \
          when 'month' then to_char(f.start_on, 'YYYY-MM') else f.start_on::text end",
            "period",
            "cycle_replaced_period",
        ),
    ] {
        // Lock in the importer's order. Read the other sources in a fresh statement after
        // waiting, so two files withdrawn together cannot each count the other as live.
        let locked: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(format!(
            "select f.id from {table} f where f.status in ('current', 'provisional') \
             and (f.src_id in (select id from src where document_id = $1) \
               or f.id in (select l.{column} from cycle_source_link l join src s on s.id = l.src_id \
                           where s.document_id = $1)) order by f.id for update"
        )))
        .bind(doc)
        .fetch_all(&mut *conn)
        .await?;
        if locked.is_empty() {
            continue;
        }
        let rows: Vec<(Uuid, bool, String)> = sqlx::query_as(AssertSqlSafe(format!(
            "select f.id, f.supersedes is not null, {date} from {table} f \
             join src s on s.id = f.src_id join document d on d.id = s.document_id \
             where f.id = any($1) and (d.id = $2 or d.status = 'retracted') \
             and not exists (select 1 from cycle_source_link l join src other on other.id = l.src_id \
                 where l.{column} = f.id and l.profile_id = f.profile_id \
                   and other.document_id is distinct from $2 and {}) order by f.id",
            ownhealth_core::cycle_history::live_link_sql("l")
        )))
        .bind(&locked)
        .bind(doc)
        .fetch_all(&mut *conn)
        .await?;
        // Superseded versions are immutable and already have a successor. Only a new
        // correction can restore the old values without forking the version chain.
        if let Some((_, _, date)) = rows.iter().find(|(_, replaces, _)| *replaces) {
            return Err(ownhealth_core::Error::coded(
                code,
                format!(
                    "This file supports a replacement. In Cycle, correct the {kind} dated {date} before retracting the file."
                ),
                json!({"date": date}),
                true,
            ));
        }
        let mut ids = Vec::new();
        for (id, _, _) in rows {
            lifecycle::retract(&mut *conn, table, id, reason).await?;
            ids.push(json!(id));
        }
        if !ids.is_empty() {
            records.insert(table.into(), Value::Array(ids));
        }
    }
    Ok(())
}

/// Returns `{"observations": [ids], "records": {table: [ids]}, "wearable_samples": n, "documents": [ids]}`.
/// `documents` are the child documents the import created (an Apple Health export's ECGs), retracted
/// with it.
pub fn retract_document_facts<'c>(
    conn: &'c mut PgConnection,
    document_id: Uuid,
    reason: &'c str,
) -> BoxFuture<'c, Result<Value>> {
    Box::pin(async move {
        // Wait for a running CGM or Garmin import so its readings are retracted too.
        lock_export_of(&mut *conn, document_id).await?;
        let mut observations: Vec<Value> = Vec::new();
        let mut records = Map::new();
        let children: Vec<Uuid> = sqlx::query_scalar(
            "update document set status = 'retracted', status_reason = $2 where flags->>'parent_document' = $1 \
             and status = 'active' returning id",
        )
        .bind(document_id.to_string())
        .bind(reason)
        .fetch_all(&mut *conn)
        .await?;
        for child in &children {
            retract_document_facts(&mut *conn, *child, reason).await?;
        }
        retract_cycle_rows(&mut *conn, document_id, reason, &mut records).await?;
        let mut tables: Vec<&str> = LIFECYCLE_TABLES.to_vec();
        tables.sort_unstable();
        for table in tables {
            if matches!(table, "cycle_entry" | "cycle_interval") {
                continue;
            }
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
        sqlx::query(
            "update document set flags = flags - array['import', 'apple_health', 'fhir_issuer', 'fhir_bundles']
             where id = $1",
        )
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

#[derive(PartialEq, sqlx::FromRow)]
struct ExportDocument {
    profile_id: Option<Uuid>,
    export_kind: Option<String>,
    mime: String,
    shc: bool,
}

async fn export_document(conn: &mut PgConnection, id: Uuid, lock_row: bool) -> Result<Option<ExportDocument>> {
    let lock = if lock_row { " for update" } else { "" };
    Ok(sqlx::query_as(AssertSqlSafe(format!(
        "select profile_id, case when flags ? 'cgm_csv' then 'cgm_csv' when flags ? 'garmin' then 'garmin' \
         when flags ? 'strava' then 'strava' when flags ? 'fitbit_takeout' then 'fitbit_takeout' end as export_kind,
         mime, flags ? 'shc' as shc from document where id = $1{lock}"
    )))
    .bind(id)
    .fetch_optional(conn)
    .await?)
}

/// Apple Health ZIP files can include FHIR clinical resources, and a SMART Health Card's bundle can
/// add relatives whatever its MIME type.
pub fn imports_family_members(mime: &str, shc: bool) -> bool {
    shc || matches!(
        mime,
        "application/fhir+json" | "application/fhir+ndjson" | "application/zip"
    )
}

async fn lock_export_snapshot(conn: &mut PgConnection, hint: Option<&ExportDocument>) -> Result<()> {
    if let Some(hint) = hint
        && let (Some(owner), Some(kind)) = (hint.profile_id, &hint.export_kind)
    {
        lock_exports(conn, owner, kind).await?;
    }
    Ok(())
}

/// Take the hinted owner's export lock, then the document row. If the owner or export kind changed,
/// the caller must roll back its savepoint before retrying with fresh profile and export locks.
pub async fn try_lock_export_document(
    conn: &mut PgConnection,
    document_id: Uuid,
    owner: Option<Uuid>,
    family_import: bool,
) -> Result<bool> {
    let hint = export_document(&mut *conn, document_id, false).await?;
    if hint.as_ref().and_then(|row| row.profile_id) != owner
        || hint
            .as_ref()
            .is_some_and(|row| imports_family_members(&row.mime, row.shc))
            != family_import
    {
        return Ok(false);
    }
    lock_export_snapshot(&mut *conn, hint.as_ref()).await?;
    Ok(export_document(conn, document_id, true).await? == hint)
}

/// Lock a family-producing import or projected export's profile before its advisory key and document row.
/// Release stale locks before retrying if a concurrent move changes the owner.
pub async fn lock_export_of(conn: &mut PgConnection, document_id: Uuid) -> Result<()> {
    for _ in 0..crate::jobs::MAX_REASSIGN_RETRIES {
        let mut sp = conn.begin().await?;
        let hint = export_document(&mut sp, document_id, false).await?;
        if let Some(hint) = &hint
            && let Some(owner) = hint.profile_id
        {
            if imports_family_members(&hint.mime, hint.shc) {
                // Family-member retraction needs this mode before the document lock.
                ownhealth_core::access::lock_profile_for_update(&mut sp, owner).await?;
            } else if hint.export_kind.is_some() {
                ownhealth_core::access::lock_profile_for_share(&mut sp, owner).await?;
            }
        }
        lock_export_snapshot(&mut sp, hint.as_ref()).await?;
        if export_document(&mut sp, document_id, true).await? == hint {
            sp.commit().await?;
            return Ok(());
        }
        sp.rollback().await?;
    }
    Err(ownhealth_core::Error::Lifecycle(format!(
        "document {document_id} changed repeatedly while locking its export"
    )))
}

pub use ownhealth_core::documents::lock_exports;
