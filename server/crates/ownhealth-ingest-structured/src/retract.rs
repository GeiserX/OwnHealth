//! Withdraw everything one document brought in, for a retraction or a move to another profile
//! (`ingest/retract.py`).
//!
//! A document reaches the current view three ways: observations carry `document_id`; records,
//! encounters, notes and genome findings link through their `src.document_id`; wearable samples carry
//! `document_id` (0200); child documents (an export's ECGs) carry `flags.parent_document` and are
//! retracted with it and marked `flags.left_with_export`. The facts are retracted (kept, out of the current view); samples have no
//! lifecycle, so they are deleted and the rollups they fed rebuilt. The document's import flags are
//! cleared, so importing it again runs the import instead of returning the old summary. The Low and High
//! marks of a CGM export (`cgm_marker`) are its own rows: they go with it, and with the flag that says
//! they are stored.
//!
//! Samples another still-active export also holds belong to whichever export brought them first
//! (Apple Health, CGM and Garmin exports) or last (Gadgetbridge, whose exports are cumulative); they
//! leave with that one. A retracted Gadgetbridge, CGM, Garmin or Apple Health export queues the profile's
//! other active exports of its kind for import again, so what they hold comes back. An ECG or a
//! clinical record that two Apple Health exports hold does too. A lab result that another report repeats stays with that
//! report ([`crate::hand_over`]).

use std::collections::{BTreeMap, BTreeSet};

use futures::future::BoxFuture;
use ownhealth_core::Result;
use ownhealth_core::documents::{LEFT_WITH_EXPORT, REIMPORTED_EXPORTS};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::jobs::{Job, JobError};
use ownhealth_core::lifecycle::{self, LIFECYCLE_TABLES};
use ownhealth_core::lock_set::lock_record_writers;
use ownhealth_core::review_locks::DocumentState;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use uuid::Uuid;

use crate::wearables::{self, STAGED_SAMPLES, StagingAccess};

/// Operation withdrawing a document's facts, used to tailor access-refusal messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WithdrawOp {
    Retract,
    Move,
}

/// A table of Cycle records, and how a withdrawal of files finds, locks and names its rows.
struct CycleTable {
    table: &'static str,
    /// The column of `cycle_source_link` that names a row of it.
    column: &'static str,
    /// The live rows that the files `$1` support, locked in the importer's order.
    lock_sql: &'static str,
    /// The date of a row, for a refusal.
    date: &'static str,
    kind: &'static str,
    /// The error code of a row that replaces another one.
    code: &'static str,
}

static CYCLE_TABLES: [CycleTable; 2] = [
    CycleTable {
        table: "cycle_entry",
        column: "entry_id",
        lock_sql: "select f.id from cycle_entry f where f.status in ('current', 'provisional') \
             and (f.src_id in (select id from src where document_id = any($1)) \
               or f.id in (select l.entry_id from cycle_source_link l join src s on s.id = l.src_id \
                           where s.document_id = any($1))) order by f.id for update",
        date: "f.entry_date::text",
        kind: "day",
        code: "cycle_replaced_day",
    },
    CycleTable {
        table: "cycle_interval",
        column: "interval_id",
        lock_sql: "select f.id from cycle_interval f where f.status in ('current', 'provisional') \
             and (f.src_id in (select id from src where document_id = any($1)) \
               or f.id in (select l.interval_id from cycle_source_link l join src s on s.id = l.src_id \
                           where s.document_id = any($1))) order by f.id for update",
        date: "case f.start_precision when 'year' then to_char(f.start_on, 'YYYY') \
          when 'month' then to_char(f.start_on, 'YYYY-MM') else f.start_on::text end",
        kind: "period",
        code: "cycle_replaced_period",
    },
];

/// A Cycle row that leaves: its id, whether it replaces another one, and its date.
type LeavingRow = (Uuid, bool, String);

/// The Cycle rows that a withdrawal of `docs` together takes along: no other live file or source supports them.
///
/// This is the one place that asks for Cycle access: a caller without it cannot withdraw a Cycle record or learn its
/// date/id as a side effect of retracting or moving an ordinary document that is its last live source.
async fn leaving_cycle_rows(
    conn: &mut PgConnection,
    docs: &[Uuid],
    state: &DocumentState,
    can_touch_cycle: bool,
    op: WithdrawOp,
) -> Result<Vec<(&'static CycleTable, Vec<LeavingRow>)>> {
    // A cycle import holds its profile's period lock from its plan to its commit. The withdrawal's plan
    // took that lock before the document row when the file held cycle data (`review_locks`), so a
    // withdrawal either lands before an import plans, which then sees the file gone, or waits until
    // the import commits: an import never writes a plan whose source left meanwhile. It is never taken
    // here, after the document row: an import that files the same bytes holds it and then waits for
    // that row. A file without cycle data under the locks has no rows for an import to plan on.
    let owners: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as("select id, profile_id from document where id = any($1)")
        .bind(docs)
        .fetch_all(&mut *conn)
        .await?;
    let held: Vec<Uuid> = owners
        .into_iter()
        .filter(|(_, owner)| owner.is_some_and(|profile| state.holds_cycle_periods(profile)))
        .map(|(id, _)| id)
        .collect();
    let mut leaving = Vec::new();
    if held.is_empty() {
        return Ok(leaving);
    }
    for cycle in &CYCLE_TABLES {
        // Lock in the importer's order. Read the other sources in a fresh statement after
        // waiting, so two files withdrawn together cannot each count the other as live.
        let locked: Vec<Uuid> = sqlx::query_scalar(cycle.lock_sql)
            .bind(&held)
            .fetch_all(&mut *conn)
            .await?;
        if locked.is_empty() {
            continue;
        }
        let CycleTable {
            table, column, date, ..
        } = cycle;
        let rows: Vec<LeavingRow> = sqlx::query_as(AssertSqlSafe(format!(
            "select f.id, f.supersedes is not null, {date} from {table} f \
             join src s on s.id = f.src_id join document d on d.id = s.document_id \
             where f.id = any($1) and (d.id = any($2) or d.status = 'retracted') \
             and not exists (select 1 from cycle_source_link l join src other on other.id = l.src_id \
                 where l.{column} = f.id and l.profile_id = f.profile_id \
                   and (other.document_id = any($2)) is not true and {}) order by f.id",
            ownhealth_core::cycle_history::live_link_sql("l")
        )))
        .bind(&locked)
        .bind(docs)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            continue;
        }
        if !can_touch_cycle {
            let message = match op {
                WithdrawOp::Retract => "This document cannot be retracted with your current access.",
                WithdrawOp::Move => "This document cannot be moved with your current access.",
            };
            return Err(ownhealth_core::Error::AccessDenied {
                code: "insufficient_scope".into(),
                message: message.into(),
                allowed: Vec::new(),
            });
        }
        leaving.push((cycle, rows));
    }
    Ok(leaving)
}

/// Whether [`retract_locked_document_facts`] of this document, with the documents it brought in, would withdraw a Cycle
/// record. It is refused as that call refuses it when the caller has no Cycle access. A move asks this before it says
/// that something was saved from the file.
pub async fn withdraws_cycle_records(
    conn: &mut PgConnection,
    document_id: Uuid,
    state: &DocumentState,
    can_touch_cycle: bool,
    op: WithdrawOp,
) -> Result<bool> {
    let mut docs: BTreeSet<Uuid> = state.tree.keys().copied().collect();
    docs.insert(document_id);
    let docs: Vec<Uuid> = docs.into_iter().collect();
    let leaving = leaving_cycle_rows(conn, &docs, state, can_touch_cycle, op).await?;
    Ok(!leaving.is_empty())
}

/// A cycle version keeps its original source forever. When that file leaves, a live link can
/// still support the version. Check linked versions too, in case this was their last live file.
async fn retract_cycle_rows(
    conn: &mut PgConnection,
    doc: Uuid,
    reason: &str,
    records: &mut Map<String, Value>,
    state: &DocumentState,
    can_touch_cycle: bool,
    op: WithdrawOp,
) -> Result<()> {
    for (cycle, rows) in leaving_cycle_rows(&mut *conn, &[doc], state, can_touch_cycle, op).await? {
        // Superseded versions are immutable and already have a successor. Only a new
        // correction can restore the old values without forking the version chain.
        let kind = cycle.kind;
        if let Some((_, _, date)) = rows.iter().find(|(_, replaces, _)| *replaces) {
            return Err(ownhealth_core::Error::coded(
                cycle.code,
                format!(
                    "This file supports a replacement. In Cycle, correct the {kind} dated {date} before retracting the file."
                ),
                json!({"date": date}),
                true,
            ));
        }
        let mut ids = Vec::new();
        for (id, _, _) in rows {
            lifecycle::retract(&mut *conn, cycle.table, id, reason).await?;
            ids.push(json!(id));
        }
        records.insert(cycle.table.into(), Value::Array(ids));
    }
    Ok(())
}

/// System/test-only helper: locks the document and withdraws all its facts with full Cycle
/// authority (`can_touch_cycle = true`). User-facing routes must lock first and call
/// [`retract_locked_document_facts`] with the caller's `CYCLE_DATA` permission.
///
/// Returns `{"observations": [ids], "records": {table: [ids]}, "wearable_samples": n, "documents": [ids]}`.
/// `documents` are the child documents the import created (an Apple Health export's ECGs), retracted
/// with it.
pub fn retract_document_facts_as_system<'c>(
    conn: &'c mut PgConnection,
    document_id: Uuid,
    reason: &'c str,
) -> BoxFuture<'c, Result<Value>> {
    Box::pin(async move {
        // In a transaction of its own: a savepoint under the caller's, a transaction under a bare
        // connection, so the locks hold until the retraction's writes are done.
        let mut tx = conn.begin().await?;
        // Wait for a running CGM or Garmin import so its readings are retracted too. The plan locks
        // the documents it brought in with it (a child can sit on another profile once it moved), each
        // profile in its order.
        let locked = ownhealth_core::review_locks::lock_document_for_change(&mut tx, document_id, None).await?;
        match retract_locked_document_facts(&mut tx, document_id, reason, &locked, true, WithdrawOp::Retract).await {
            Ok(done) => {
                tx.commit().await?;
                Ok(done)
            }
            Err(e) => {
                tx.rollback().await?;
                Err(e)
            }
        }
    })
}

/// [`retract_document_facts_as_system`] for a caller that already locked the document's change
/// (`review_locks::lock_document_for_change` or `lock_document_for_retraction`): `state` is what those
/// locked. Only children in its tree are retracted, and only its peers are imported again: a child or a
/// peer that became active after the locks were taken is not locked, and stays as it is.
///
/// `can_touch_cycle` must be `true` only when the caller holds Cycle authority (`CYCLE_DATA`);
/// when `false`, a withdrawal that would retract or reveal a Cycle entry or period is refused.
pub fn retract_locked_document_facts<'c>(
    conn: &'c mut PgConnection,
    document_id: Uuid,
    reason: &'c str,
    state: &'c DocumentState,
    can_touch_cycle: bool,
    op: WithdrawOp,
) -> BoxFuture<'c, Result<Value>> {
    Box::pin(async move {
        let locked = state.tree.get(&document_id).cloned().unwrap_or_default();
        let mut observations: Vec<Value> = Vec::new();
        let leaving: Vec<Uuid> = state.tree.keys().copied().chain([document_id]).collect();
        let mut records = Map::new();
        lock_printed_results(&mut *conn, &leaving).await?;
        let children: Vec<Uuid> = sqlx::query_scalar(
            "update document set status = 'retracted', status_reason = $2, \
             flags = flags || jsonb_build_object($4::text, true) where flags->>'parent_document' = $1 \
             and status = 'active' and id = any($3) returning id",
        )
        .bind(document_id.to_string())
        .bind(reason)
        .bind(&locked)
        .bind(LEFT_WITH_EXPORT)
        .fetch_all(&mut *conn)
        .await?;
        for child in &children {
            retract_locked_document_facts(&mut *conn, *child, reason, state, can_touch_cycle, op).await?;
        }
        retract_cycle_rows(
            &mut *conn,
            document_id,
            reason,
            &mut records,
            state,
            can_touch_cycle,
            op,
        )
        .await?;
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
                if table == "observation" {
                    // a value that another report repeats stays, as a new result of that report
                    crate::hand_over::withdraw(&mut *conn, *id, reason, &leaving).await?;
                } else {
                    lifecycle::retract(&mut *conn, table, *id, reason).await?;
                }
            }
            let ids: Vec<Value> = ids.iter().map(|i| json!(i.to_string())).collect();
            if table == "observation" {
                observations = ids;
            } else if !ids.is_empty() {
                records.insert(table.to_string(), Value::Array(ids));
            }
        }
        // The file's publications stop counting: its placement closes (a move closed it first, as
        // moved). Shared relatives resolve again from their remaining inputs; one whose files now
        // disagree gets a conflict to review.
        let fed = ownhealth_core::family::intake::fed_ancestors(&mut *conn, document_id).await?;
        if ownhealth_core::family::intake::close(&mut *conn, document_id, "retracted").await? {
            ownhealth_core::family::intake::flag_fed(&mut *conn, &fed).await?;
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
        sqlx::query("delete from cgm_marker where document_id = $1")
            .bind(document_id)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "update document set flags = (flags - array['import', 'apple_health', 'fhir_issuer', 'fhir_bundles'])
               #- '{cgm_csv,markers}' where id = $1",
        )
        .bind(document_id)
        .execute(&mut *conn)
        .await?;
        if !gone.is_empty() || !children.is_empty() {
            reimport_cumulative(&mut *conn, document_id, &state.peers).await?;
        } else if !observations.is_empty() || !records.is_empty() {
            // another Apple Health export can hold these records and share no reading with this one
            reimport_kind(
                &mut *conn,
                document_id,
                "apple_health_zip",
                "apple_health",
                &state.peers,
            )
            .await?;
        }
        Ok(json!({
            "observations": observations,
            "records": records,
            "wearable_samples": gone.len(),
            "documents": children.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
        }))
    })
}

/// Takes the turn of each person whose printed reports are among `documents`, before the first result is locked. An
/// import of a printed report takes it too, and locks the results that it cites in the order of its page.
async fn lock_printed_results(conn: &mut PgConnection, documents: &[Uuid]) -> Result<()> {
    let persons: Vec<Uuid> = sqlx::query_scalar(
        "select distinct profile_id from document where id = any($1) and profile_id is not null \
         and (mime = 'application/pdf' or mime like 'image/%') order by profile_id",
    )
    .bind(documents)
    .fetch_all(&mut *conn)
    .await?;
    for person in persons {
        lock_record_writers(&mut *conn, person, &["observation"]).await?;
    }
    Ok(())
}

/// The exports of the same kind and profile that are still active, and locked with the retraction
/// (`peers`), are imported again, so the samples the retracted export held in their place come back with
/// them.
async fn reimport_cumulative(conn: &mut PgConnection, document_id: Uuid, peers: &BTreeSet<Uuid>) -> Result<()> {
    for (kind, flag) in REIMPORTED_EXPORTS {
        reimport_kind(&mut *conn, document_id, kind, flag, peers).await?;
    }
    Ok(())
}

/// Queue the profile's other active exports of `kind` (those whose flags hold `flag`) for import again,
/// with their import summary cleared. A CGM export also calls it when its own readings are replaced.
/// An export keeps `flag` from its first import on, so one whose last run again died (its summary still
/// cleared) is queued too. A file without `flag` was never read as such an export and stays as it is. Only
/// exports among `peers` change: the caller locked those with the document, before its row
/// (`review_locks::DocumentState::peers`, `review_locks::lock_export_import`).
pub async fn reimport_kind(
    conn: &mut PgConnection,
    document_id: Uuid,
    kind: &str,
    flag: &str,
    peers: &BTreeSet<Uuid>,
) -> Result<()> {
    let Some(job) = ownhealth_core::documents::job_kind(kind) else {
        return Ok(());
    };
    let mime = ownhealth_core::documents::stored_mime(kind).unwrap_or_default();
    let peers: Vec<Uuid> = peers.iter().copied().collect();
    let others: Vec<Uuid> = sqlx::query_scalar(
        "update document o set flags = o.flags - 'import' from document d where d.id = $1 and d.mime = $2 \
         and o.mime = $2 and o.profile_id = d.profile_id and o.id <> d.id and o.status = 'active' \
         and o.flags ? $3 and o.id = any($4) returning o.id",
    )
    .bind(document_id)
    .bind(mime)
    .bind(flag)
    .bind(&peers)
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
    // the plan takes the household history head first when the document fed shared relatives
    ownhealth_core::review_locks::lock_document_for_change(conn, document_id, None).await?;
    Ok(())
}

/// Locks the stored document that `job` reads again, as a move or a retraction locks it, so neither changes it while
/// the import runs. When the document has left the profile that a move queued the job for, gives the answer of a run
/// that reads nothing: the later move queued a run of its own.
pub async fn lock_stored_document(
    conn: &mut PgConnection,
    job: &Job,
) -> std::result::Result<Option<ImportSummary>, JobError> {
    let document_id = job.uuid("document_id")?;
    lock_export_of(&mut *conn, document_id).await?;
    let owner: Option<Option<Uuid>> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(document_id)
        .fetch_optional(&mut *conn)
        .await?;
    let owner = owner.ok_or_else(|| JobError::permanent("the document is gone"))?;
    let queued_for = job.str("profile_id").and_then(|p| Uuid::parse_str(p).ok());
    if queued_for.is_none() || owner == queued_for {
        return Ok(None);
    }
    let mut left = ImportSummary::new(document_id.to_string());
    left.reasons.insert("moved".into(), 1);
    Ok(Some(left))
}
