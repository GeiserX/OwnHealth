//! Jobs `import.fhir_bundle` and `import.apple_health` (`jobs/kinds/{fhir,apple_health}.py`): store
//! the uploaded file as a document, then import it, in one transaction.

use ownhealth_core::Error;
use ownhealth_core::blobs::{BlobOwner, BlobStore, ImportHold};
use ownhealth_core::documents::{NewDocument, create_document, create_document_without_reactivation};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::jobs::{self, Job, JobContext, JobError};
use ownhealth_core::lock_set::{RowMode, lock_document};
use serde_json::Value;
use sqlx::{Connection as _, PgConnection, Postgres, Transaction};
use uuid::Uuid;

pub use ownhealth_core::review_locks::MAX_REASSIGN_RETRIES;

/// Locked document metadata fetched after acquiring its profile lock first.
#[derive(Debug)]
pub struct LockedDocument {
    pub profile_id: Option<Uuid>,
    pub household_id: Uuid,
    pub status: String,
    pub sha: String,
    pub mime: String,
    pub filename: Option<String>,
    pub flags: Value,
}

/// Extract `profile_id` from a blob-backed job payload (one without `document_id`).
pub(crate) fn blob_job_profile_id(payload: &Value) -> Option<Uuid> {
    (!py::truthy(payload.get("document_id")))
        .then(|| uuid_field(payload, "profile_id").ok())
        .flatten()
}

/// The first lock step of an import that may add shared family history on `profile`: the
/// household's history head, then the profile (`FOR NO KEY UPDATE`). A move of a tracked file takes
/// the head and then waits for the profile, so an import that locked the profile first and then
/// waited for the head would deadlock with it (`docs/design/shared-ancestor-sources.md`, section
/// 5.7). Every import entry point that can publish relatives takes its first locks here; a debug
/// build fails any path that locks a profile before the head (`access::note_profile_locked`).
/// Returns whether the profile exists.
pub async fn lock_history_then_profile(conn: &mut PgConnection, profile: Uuid) -> ownhealth_core::Result<bool> {
    ownhealth_core::family::shared::lock_history_of_profile(&mut *conn, profile).await?;
    ownhealth_core::access::lock_profile_for_update(conn, profile).await
}

/// The sanctioned C-CDA and FHIR job helper for locking a document and fetching its metadata.
/// Follow the order in [`ownhealth_core::review_locks`].
///
/// Lock the document's profile (`FOR NO KEY UPDATE`) before locking the document (`FOR UPDATE`),
/// starting each retry savepoint before the tentative profile lock so a reassignment rollback
/// releases both locks. Fails with a clear error after `MAX_REASSIGN_RETRIES` reassignments.
pub async fn lock_profile_then_document(
    conn: &mut PgConnection,
    document_id: Uuid,
    approved_profile: Option<Uuid>,
) -> ownhealth_core::Result<Option<LockedDocument>> {
    lock_profile_then_document_with_limit(conn, document_id, approved_profile, MAX_REASSIGN_RETRIES).await
}

pub async fn lock_profile_then_document_with_limit(
    conn: &mut PgConnection,
    document_id: Uuid,
    approved_profile: Option<Uuid>,
    max_retries: usize,
) -> ownhealth_core::Result<Option<LockedDocument>> {
    type DocRow = (Option<Uuid>, Uuid, String, String, String, Option<String>, Value);
    let mut hint = approved_profile;
    let mut attempts = 0usize;
    loop {
        if hint.is_none() {
            hint = sqlx::query_scalar::<_, Option<Uuid>>("select profile_id from document where id = $1")
                .bind(document_id)
                .fetch_optional(&mut *conn)
                .await?
                .flatten();
        }
        let mut sp = conn.begin().await?;
        let locked_profile = if let Some(pid) = hint {
            ownhealth_core::access::lock_profile_for_update(&mut sp, pid).await?;
            Some(pid)
        } else {
            None
        };
        if !lock_document(&mut sp, document_id, RowMode::Update).await?.taken() {
            sp.commit().await?;
            return Ok(None);
        }
        let row: Option<DocRow> = sqlx::query_as(
            "select profile_id, household_id, status, encode(blob_sha256, 'hex'), mime, filename, flags
             from document where id = $1",
        )
        .bind(document_id)
        .fetch_optional(&mut *sp)
        .await?;
        let Some((profile_id, household_id, status, sha, mime, filename, flags)) = row else {
            sp.commit().await?;
            return Ok(None);
        };
        if approved_profile.is_none() && profile_id.is_some() && profile_id != locked_profile {
            sp.rollback().await?;
            attempts += 1;
            if attempts >= max_retries {
                return Err(Error::Lifecycle(format!(
                    "document {document_id} was reassigned repeatedly during import"
                )));
            }
            hint = profile_id;
            continue;
        }
        sp.commit().await?;
        return Ok(Some(LockedDocument {
            profile_id,
            household_id,
            status,
            sha,
            mime,
            filename,
            flags,
        }));
    }
}

use crate::py;

fn uuid_field(payload: &Value, key: &str) -> Result<Uuid, JobError> {
    let v = payload
        .get(key)
        .ok_or_else(|| JobError::permanent(format!("bad payload: '{key}'")))?;
    Uuid::parse_str(&py::py_str(Some(v)))
        .map_err(|_| JobError::permanent("bad payload: badly formed hexadecimal UUID string"))
}

/// The document a structured-import job works on: given in the payload, or made from its blob. A
/// malformed payload or a blob that is not stored cannot heal on a retry: it fails for good.
pub async fn document_for(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    payload: &Value,
    mime: &str,
    channel: &str,
) -> Result<Uuid, JobError> {
    document_of_type(conn, blobs, payload, mime, channel, "other").await
}

/// [`document_for`], with the `doc_type` a new document gets (a wearables importer gives
/// `ownhealth_core::documents::WEARABLES_DOC_TYPE`).
pub async fn document_of_type(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    payload: &Value,
    mime: &str,
    channel: &str,
    doc_type: &str,
) -> Result<Uuid, JobError> {
    if py::truthy(payload.get("document_id")) {
        return uuid_field(payload, "document_id");
    }
    let sha = payload
        .get("blob_sha256")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let household_id = uuid_field(payload, "household_id")?;
    let profile_id = uuid_field(payload, "profile_id")?;
    let owner = BlobOwner::Profile(profile_id);
    let Some(sha) = sha.filter(|s| blobs.exists(owner, s)) else {
        return Err(JobError::permanent(format!(
            "{}: the uploaded file is not in the blob store",
            py::py_str(payload.get("filename"))
        )));
    };
    let size = blobs.size(owner, sha).map_err(|e| JobError::from(Error::from(e)))? as i64;
    let filename = payload.get("filename").and_then(Value::as_str);
    let upload = NewDocument {
        filename,
        channel,
        doc_type: Some(doc_type),
        ..NewDocument::upload(household_id, Some(profile_id), sha, mime, size)
    };
    let reviewed = payload["reviewed_ingest"].as_bool() == Some(true);
    let doc = if reviewed && channel == "fhir" {
        create_document_without_reactivation(&mut *conn, &upload).await?
    } else {
        let doc = create_document(&mut *conn, &upload).await?;
        if reviewed {
            ownhealth_core::documents::mark_reviewed_ingest(conn, doc.id).await?;
        }
        doc
    };
    Ok(doc.id)
}

/// The answer an earlier attempt of this job left, read before a retry does anything. It belongs to
/// the job, even when its document has moved or was removed since.
async fn kept_result(pool: &sqlx::PgPool, job: &Job) -> Result<Option<Value>, JobError> {
    if job.attempts <= 1 {
        return Ok(None);
    }
    saved_result(pool, job.id, &job.kind).await
}

/// Puts the import's answer on its job, in the transaction that saves the entries: a worker can die
/// after the commit and before the job is marked done. From that commit on the document holds the file, so the
/// job lets it go in the same update (`upload_released`): a move of the document right after it takes the old
/// copy along, and no later run of the job reads the file. When another worker took the job meanwhile and
/// its answer is saved, that answer stays and is returned, whatever this worker found: the file imported
/// already, or withdrawn since. The condition is part of the update, so it is checked again after a wait
/// for the other worker's commit.
///
/// A worker can also come here after its lease ended and somebody was told that the import failed. Then this is an
/// error, so its transaction ends without the entries and what that person read stays true. A job that is `failed`
/// and has no `job_failed` item yet still takes the answer, and the pass that would file the item ends it as done.
pub(crate) async fn keep_result(conn: &mut PgConnection, job: &Job, summary: ImportSummary) -> Result<Value, JobError> {
    let result = summary.to_value();
    // the row first and the item by a statement of its own, which sees what the holder of the row committed
    sqlx::query("select id from job where id = $1 and kind = $2 for no key update")
        .bind(job.id)
        .bind(&job.kind)
        .execute(&mut *conn)
        .await?;
    refuse_reported(&mut *conn, job).await?;
    let written = sqlx::query(
        "update job set result = $3, \
         payload = case when $3::jsonb->>'document_id' is null then payload \
         else payload || '{\"upload_released\": true}' end \
         where id = $1 and kind = $2 and result->>'document_id' is null",
    )
    .bind(job.id)
    .bind(&job.kind)
    .bind(&result)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if written == 0
        && let Some(done) = saved_result(&mut *conn, job.id, &job.kind).await?
    {
        return Ok(done);
    }
    Ok(result)
}

pub async fn import_fhir_job(ctx: JobContext, job: Job) -> Result<Option<Value>, JobError> {
    let ndjson = job.payload.get("format").and_then(Value::as_str) == Some("ndjson");
    let mime = if ndjson {
        "application/fhir+ndjson"
    } else {
        "application/fhir+json"
    };
    let mut tx = ctx.pool.begin().await?;
    let approved_profile = if job.payload["reviewed_ingest"].as_bool() == Some(true) {
        // An explicit null means no document existed at approval. Older payloads
        // have no binding and cannot establish which document was approved.
        match job.payload.get("document_id") {
            Some(Value::Null) => {}
            _ => {
                uuid_field(&job.payload, "document_id")?;
            }
        }
        Some(uuid_field(&job.payload, "profile_id")?)
    } else {
        None
    };
    if let Some(pid) = approved_profile.or_else(|| {
        (!py::truthy(job.payload.get("document_id")))
            .then(|| uuid_field(&job.payload, "profile_id").ok())
            .flatten()
    }) {
        // a FHIR file may carry relatives: the history head before the profile, as every entry
        // point that imports them takes it (#305 review round 4)
        lock_history_then_profile(&mut tx, pid).await?;
    }
    // another worker may have finished this job while this one waited for the lock, and the document
    // may be gone since: to look later would bring it back
    if let Some(done) = saved_result(&mut *tx, job.id, &job.kind).await? {
        return Ok(Some(done));
    }
    let doc = document_for(&mut tx, &ctx.blobs, &job.payload, mime, "fhir").await?;
    let reviewed = approved_profile.map(|profile| (profile, ndjson));
    let summary = crate::fhir::import_fhir_for_profile(&mut tx, &ctx.blobs, doc, reviewed)
        .await
        .map_err(|e| match e {
            // malformed JSON or resource: a retry cannot help
            Error::Invalid(m) => JobError::permanent(format!("not a readable FHIR file: {m}")),
            other => JobError::from(other),
        })?;
    let result = keep_result(&mut tx, &job, summary).await?;
    tx.commit().await?;
    Ok(Some(result))
}

fn map_apple_health_err(e: Error) -> JobError {
    match e {
        Error::Upload(m) => JobError::permanent(m),
        Error::Invalid(m) => JobError::permanent(format!("not a readable Apple Health export: {m}")),
        other => JobError::from(other),
    }
}

/// A committed result belongs to the job even after its document moves or is removed.
pub(crate) async fn saved_result<'c>(
    executor: impl sqlx::PgExecutor<'c>,
    job_id: i64,
    kind: &str,
) -> Result<Option<Value>, JobError> {
    Ok(
        sqlx::query_scalar("select result from job where id = $1 and kind = $2 and result->>'document_id' is not null")
            .bind(job_id)
            .bind(kind)
            .fetch_optional(executor)
            .await?,
    )
}

/// The answer that an upload's import saved on its job ([`keep_upload_result`]). None for a job that reads a stored
/// document again: a retraction can count on that job to run once more, so nothing may answer for it.
pub async fn saved_upload_result<'c>(
    executor: impl sqlx::PgExecutor<'c>,
    job: &Job,
) -> Result<Option<Value>, JobError> {
    if py::truthy(job.payload.get("document_id")) {
        return Ok(None);
    }
    saved_result(executor, job.id, &job.kind).await
}

/// An error when somebody was told that `job` failed ([`jobs::reported_as_failed`]): the import that asks here ends
/// without its entries, and the person can send the file again. The last step before the commit. An import of a stored
/// file holds its document by then, and no item is filed while it does, so it asks for no lock on its job.
pub async fn refuse_reported(conn: &mut PgConnection, job: &Job) -> Result<(), JobError> {
    if jobs::reported_as_failed(conn, job).await? {
        return Err(JobError::retry(
            "the job was reported as failed before its import was saved",
        ));
    }
    Ok(())
}

/// The last step of an upload's import before it writes its answer: holds the job's row until the commit, so nobody
/// can report a failure meanwhile, and refuses when somebody did ([`refuse_reported`]). An upload's job names no
/// document that would keep the item back, so the row is all that both sides ask for.
///
/// The wait ends after 500 ms: the import holds its profile and its document, and who holds the row can wait for one of
/// them. Then this is an error, nothing of the import is saved, and a later run reads the upload again.
pub async fn hold_upload_job(conn: &mut PgConnection, job: &Job) -> Result<(), JobError> {
    let mut limited = conn.begin().await?;
    sqlx::query("set local lock_timeout = '500ms'")
        .execute(&mut *limited)
        .await?;
    let held = sqlx::query("select id from job where id = $1 and kind = $2 for no key update")
        .bind(job.id)
        .bind(&job.kind)
        .execute(&mut *limited)
        .await;
    match held {
        // the lock outlives the savepoint, and the limit is for this wait alone
        Ok(_) => limited.commit().await?,
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("55P03") => {
            limited.rollback().await?;
            return Err(JobError::retry(
                "the import could not be saved, because something else was using its job",
            ));
        }
        Err(error) => return Err(error.into()),
    }
    sqlx::query("reset lock_timeout").execute(&mut *conn).await?;
    // a statement of its own, which sees what the last holder of the row committed
    refuse_reported(conn, job).await
}

/// The last step of an import before its commit. An upload's answer goes on its job, which lets its file go, as in
/// [`keep_result`]. The job of a stored file gets no answer. Either is refused when somebody was told that the job
/// failed ([`hold_upload_job`], [`refuse_reported`]).
pub async fn keep_upload_result(conn: &mut PgConnection, job: &Job, result: &Value) -> Result<(), JobError> {
    if py::truthy(job.payload.get("document_id")) {
        return refuse_reported(conn, job).await;
    }
    hold_upload_job(&mut *conn, job).await?;
    sqlx::query(
        "update job set result = $3, payload = payload || '{\"upload_released\": true}' \
         where id = $1 and kind = $2 and result->>'document_id' is null and $3::jsonb->>'document_id' is not null",
    )
    .bind(job.id)
    .bind(&job.kind)
    .bind(result)
    .execute(conn)
    .await?;
    Ok(())
}

/// Hold the job row through apply so the receipt or a partition wait settles before the reaper.
async fn lock_apple_health_job(conn: &mut PgConnection, job: &Job) -> Result<Option<Value>, JobError> {
    let stored: Option<(String, Option<Value>)> =
        sqlx::query_as("select state, result from job where id = $1 and kind = 'import.apple_health' for update")
            .bind(job.id)
            .fetch_optional(conn)
            .await?;
    if let Some((state, receipt)) = stored {
        if let Some(done) = receipt.filter(|value| value["document_id"].is_string()) {
            return Ok(Some(done));
        }
        // a job recorded as failed (its file removals still owed) has ended as surely as a dead one
        if state == "dead" || state == "failed" {
            return Err(JobError::retry("Apple Health job ended before staging finished"));
        }
    }
    Ok(None)
}

async fn finish_apple_health_job(
    ctx: &JobContext,
    job: &Job,
    mut tx: Transaction<'_, Postgres>,
    result: Result<Value, JobError>,
) -> Result<Option<Value>, JobError> {
    match result {
        Ok(summary) => {
            // the job lets its file go with the answer, as in `keep_result`
            sqlx::query(
                "update job set result = $2, \
                 payload = case when $2::jsonb->>'document_id' is null then payload \
                 else payload || '{\"upload_released\": true}' end \
                 where id = $1 and kind = 'import.apple_health'",
            )
            .bind(job.id)
            .bind(&summary)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(Some(summary))
        }
        Err(error) if error.waits => {
            ctx.record_wait(&mut tx, job, &error).await?;
            tx.commit().await?;
            Err(error)
        }
        Err(error) => Err(error),
    }
}

pub async fn import_apple_health_job(ctx: JobContext, job: Job) -> Result<Option<Value>, JobError> {
    let mut recordings = ImportHold::new(&ctx.pool);
    let result = run_apple_health_job(&ctx, &job, &mut recordings).await;
    recordings.end().await;
    result
}

async fn run_apple_health_job(
    ctx: &JobContext,
    job: &Job,
    recordings: &mut ImportHold<'_>,
) -> Result<Option<Value>, JobError> {
    if let Some(done) = kept_result(&ctx.pool, job).await? {
        return Ok(Some(done));
    }
    if py::truthy(job.payload.get("document_id")) {
        let doc = uuid_field(&job.payload, "document_id")?;
        let queued_profile = job
            .payload
            .get("profile_id")
            .map(|_| uuid_field(&job.payload, "profile_id"))
            .transpose()?;
        let read = crate::apple_health::read_stored_export(&ctx.pool, &ctx.blobs, doc, queued_profile, recordings)
            .await
            .map_err(map_apple_health_err)?;
        let mut tx = ctx.pool.begin().await?;
        if let Some(done) = lock_apple_health_job(&mut tx, job).await? {
            return Ok(Some(done));
        }
        let mut apply = tx.begin().await?;
        let result = crate::apple_health::import_stored_export(
            &mut apply,
            &ctx.blobs,
            doc,
            queued_profile,
            read,
            recordings.held(),
        )
        .await
        .map(|summary| summary.to_value())
        .map_err(map_apple_health_err);
        if result.is_ok() {
            apply.commit().await?;
        } else {
            apply.rollback().await?;
        }
        return finish_apple_health_job(ctx, job, tx, result).await;
    }
    let household = uuid_field(&job.payload, "household_id")?;
    let profile_id = uuid_field(&job.payload, "profile_id")?;
    let owner = BlobOwner::Profile(profile_id);
    let sha = job
        .payload
        .get("blob_sha256")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let hash = ownhealth_core::blobs::sha256_hex_to_bytes(sha).map_err(|_| missing_apple_health_blob(&job.payload))?;
    let mut needs_staging = {
        let mut conn = ctx.pool.acquire().await?;
        saved_apple_health_import(&mut conn, household, profile_id, &hash)
            .await?
            .is_none()
    };
    loop {
        // Parse the ZIP before taking the profile lock so the lock covers only database writes.
        let parsed = if needs_staging {
            Some(if ctx.blobs.exists(owner, sha) {
                crate::apple_health::parse_export(&ctx.blobs, owner, sha)
                    .await
                    .map_err(map_apple_health_err)
            } else {
                Err(missing_apple_health_blob(&job.payload))
            })
        } else {
            None
        };
        if let Some(Ok(parsed)) = &parsed {
            recordings
                .cover(household, profile_id, &parsed.recordings())
                .await
                .map_err(map_apple_health_err)?;
        }
        let mut tx = ctx.pool.begin().await?;
        // an export whose clinical records hold a relative may publish shared family history: the
        // history head before the profile then (#305 review round 4)
        if matches!(&parsed, Some(Ok(p)) if p.carries_relatives()) {
            lock_history_then_profile(&mut tx, profile_id).await?;
        } else {
            ownhealth_core::access::lock_profile_for_update(&mut tx, profile_id).await?;
        }
        // A different lease may have committed while this worker was staging, even if staging failed.
        if let Some(done) = lock_apple_health_job(&mut tx, job).await? {
            return Ok(Some(done));
        }
        let saved = saved_apple_health_import(&mut tx, household, profile_id, &hash).await?;
        let result = match (saved, parsed) {
            (Some(done), _) => {
                // A fresh job records an arrival even when the document is already imported.
                document_for(&mut tx, &ctx.blobs, &job.payload, "application/zip", "apple_health").await?;
                Ok(crate::fhir::repeat_of(&done).to_value())
            }
            (None, Some(parsed)) => {
                let parsed = parsed?;
                let mut apply = tx.begin().await?;
                let doc = document_for(&mut apply, &ctx.blobs, &job.payload, "application/zip", "apple_health").await?;
                let result = crate::apple_health::import_apple_health_parsed(
                    &mut apply,
                    &ctx.blobs,
                    doc,
                    profile_id,
                    parsed,
                    recordings.held(),
                )
                .await
                .map(|summary| summary.to_value())
                .map_err(map_apple_health_err);
                if result.is_ok() {
                    apply.commit().await?;
                } else {
                    apply.rollback().await?;
                }
                result
            }
            (None, None) => {
                // The saved document disappeared before we got its profile lock. Stage outside the lock.
                tx.rollback().await?;
                needs_staging = true;
                continue;
            }
        };
        return finish_apple_health_job(ctx, job, tx, result).await;
    }
}

fn missing_apple_health_blob(payload: &Value) -> JobError {
    JobError::permanent(format!(
        "{}: the uploaded file is not in the blob store",
        py::py_str(payload.get("filename"))
    ))
}

async fn saved_apple_health_import(
    conn: &mut PgConnection,
    household: Uuid,
    profile: Uuid,
    hash: &[u8],
) -> Result<Option<Value>, JobError> {
    let Some(doc) = ownhealth_core::documents::find_by_blob(
        conn,
        Some(household),
        Some(profile),
        hash,
        ownhealth_core::documents::DocumentFamily::Ordinary,
    )
    .await?
    else {
        return Ok(None);
    };
    if doc.status != "active" {
        return Ok(None);
    }
    Ok(sqlx::query_scalar(
        "select flags->'import' from document
         where id = $1 and household_id = $2 and flags->'import'->>'document_id' is not null",
    )
    .bind(doc.id)
    .bind(household)
    .fetch_optional(conn)
    .await?)
}
