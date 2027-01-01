//! Postgres table job queue, run inside the app process (`jobs/__init__.py`).
//!
//! Workers claim one job with `SELECT ... FOR UPDATE SKIP LOCKED`, run its handler, and mark it
//! done. A failure retries with backoff (2^attempts * 30 s); after max_attempts the job is `dead`
//! and a `job_failed` review item appears. An error that waits for something outside the job
//! ([`JobError::waits`]: the wearable_sample partition switch, a full disk) runs again within an hour and
//! spends no attempt. Handlers must be idempotent: a job may run twice after a crash.
//!
//! Lanes register their kinds with `register_handler` from their crate's `register()`:
//!
//! ```ignore
//! jobs::register_handler("import.pdf", |ctx, job| Box::pin(import_pdf(ctx, job)));
//! ```

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::{Acquire, PgConnection, PgPool};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::blobs::BlobStore;
use crate::config::Settings;
use crate::lock_set::{RowMode, lock_document, lock_profile, try_share_document};
use crate::review::{ReviewItemIn, create_item};
use crate::storage::{Full, Volume};

pub const LEASE_SECONDS: f64 = 300.0;
/// `run_one` renews the lease this often while a handler runs.
pub const HEARTBEAT_SECONDS: u64 = 60;
pub const BACKOFF_BASE_SECONDS: f64 = 30.0;
/// How long a job whose error [`JobError::waits`] waits before it runs again.
pub const WAIT_SECONDS: f64 = 3600.0;
/// The type name of an import error that says another transaction holds a document the import needs
/// ([`crate::Error::DocumentBusy`]).
pub const BUSY: &str = "BusyError";
/// How long an import that found a document busy waits before it runs again.
pub const BUSY_SECONDS: f64 = 60.0;
/// Two imports that stopped for each other wake up to this many seconds apart, by their job ids.
const BUSY_SPREAD_SECONDS: i64 = 15;
/// A job waits for a busy document until it is this many days old. From then on each such run is a failed attempt like
/// any other, so the job ends and somebody learns of it. What holds a document is one move, retraction or import. They
/// take minutes, so a day of them in a row means that something is stuck.
pub const BUSY_WAIT_DAYS: i32 = 1;
/// The type name of the error of such a run.
pub const BUSY_WAIT_OVER: &str = "BusyWaitError";
/// The check the wearable_sample partition job (ownhealth-ops partition.rs) sets between its preparing
/// steps and the switch: it refuses samples dated on or after a cutoff. A job it refuses waits for the
/// switch, which the owner's next run makes, instead of spending its attempts.
pub const PARTITION_BOUND: &str = "wearable_sample_hist_bound";
const REAP_EVERY_SECONDS: u64 = 60;
/// The type name of a job error that says a newer version has upgraded the database.
const SCHEMA_NEWER: &str = "SchemaNewerError";
/// The type name of a job error that says a disk is full ([`Full`]): the job waits.
pub const STORAGE_FULL: &str = "StorageFullError";
/// The type name of the error an import ends with when its wait for space took [`STORAGE_WAIT_DAYS`].
pub const STORAGE_WAIT_OVER: &str = "StorageWaitError";
/// Jobs that wait for space wake in this many different minutes, the last at [`WAIT_SECONDS`].
const STORAGE_WAKE_MINUTES: i64 = 30;
/// An import waits for space until it is this many days old. Then it ends as any failed import does, so
/// the uploaded file of a disk nobody clears does not stay for ever.
pub const STORAGE_WAIT_DAYS: i32 = 30;

/// The import kinds that save their result on the job in the transaction that saves the entries. A saved
/// result (it names the document) says that the import is complete, whatever happened to its worker after. Those of
/// [`MARKS_ITS_FILE`] save it only for an upload: a job that reads a stored file again has none until it is done.
const SAVES_ITS_RESULT: [&str; 6] = [
    "import.apple_health",
    "import.fhir_bundle",
    "import.ccda",
    "import.cgm_csv",
    "import.gadgetbridge",
    "import.fit",
];

/// The imports of [`SAVES_ITS_RESULT`] whose document says whether a job that reads it again is complete, as that of an
/// export ZIP does ([`stored_file_is_done`]).
const MARKS_ITS_FILE: [&str; 3] = ["import.cgm_csv", "import.gadgetbridge", "import.fit"];

/// The imports whose job lets its uploaded file go in the transaction that saves the entries (`upload_released` in
/// its payload). One that an older version saved did not, so [`complete`] does it for them.
///
/// The [`EXPORT_ZIPS`] set the mark in that transaction too, and are not here: their own run queues the removal of the
/// ZIP right after its commit, before [`complete`]. When the worker stops between the two, [`end_saved`] queues it on
/// the last attempt, and on an earlier one the next run does. The other kinds let their file go at the end of
/// their own run.
const LETS_ITS_FILE_GO: [&str; 3] = ["import.apple_health", "import.fhir_bundle", "import.ccda"];

/// The export ZIPs that save their result in that transaction too, each with what says so there. A Garmin or
/// Strava export without readings has no document to name. The count of the files it read is written there and
/// nowhere before, so it is no progress. A Fitbit export that read no file is refused, so it is not complete.
static EXPORT_ZIPS: [(&str, &str); 3] = [
    ("import.garmin_zip", "result->'garmin'->>'files_imported' is not null"),
    ("import.strava_zip", "result->'strava'->>'files_imported' is not null"),
    (
        "import.fitbit_takeout",
        "result->'fitbit_takeout'->>'files_imported' <> '0'",
    ),
];

/// Whether `kind` brings data in. Only these are checked for space before they run, and only their wait
/// ends: a job that removes files must run on a full disk.
fn is_import(kind: &str) -> bool {
    kind.starts_with("import.")
}

/// How long job `id` waits for space: between half an hour and an hour, in steps of a minute, by its id.
/// Jobs that hit the full disk together do not all wake together.
pub fn storage_wait_seconds(id: i64) -> f64 {
    WAIT_SECONDS - 60.0 * id.rem_euclid(STORAGE_WAKE_MINUTES) as f64
}

/// The job kinds the Python backend registers; the Rust lanes register the same names.
pub const JOB_KINDS: [&str; 6] = [
    "import.pdf",
    "import.apple_health",
    "import.fhir_bundle",
    "import.genome_facts",
    "normalize.rederive",
    "state.rebuild",
];

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Job {
    pub id: i64,
    pub queue: String,
    pub kind: String,
    pub payload: Value,
    pub attempts: i32,
    pub max_attempts: i32,
    pub dedupe_key: Option<String>,
}

impl Job {
    /// A payload field as text (`payload["document_id"]` and friends).
    pub fn str(&self, key: &str) -> Option<&str> {
        self.payload.get(key).and_then(Value::as_str)
    }

    /// A payload field as a uuid; a `PermanentJobError` when missing or malformed.
    pub fn uuid(&self, key: &str) -> Result<Uuid, JobError> {
        self.str(key)
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| JobError::permanent(format!("payload has no valid {key}")))
    }
}

#[derive(Debug, Clone)]
pub struct JobContext {
    pub pool: PgPool,
    pub settings: Arc<Settings>,
    pub blobs: BlobStore,
    pub worker_id: String,
}

impl JobContext {
    pub fn new(pool: PgPool, settings: Arc<Settings>, blobs: BlobStore) -> JobContext {
        let host = hostname();
        JobContext {
            pool,
            settings,
            blobs,
            worker_id: format!("{host}:{}", std::process::id()),
        }
    }

    /// Release the lease and refund the attempt in the transaction that held the job row
    /// during apply. Once that transaction commits, the reaper cannot mistake the wait for a crash.
    pub async fn record_wait(&self, conn: &mut PgConnection, job: &Job, err: &JobError) -> sqlx::Result<()> {
        debug_assert!(err.waits);
        record_failure(conn, job, err, Guard::Worker(&self.worker_id)).await?;
        Ok(())
    }

    /// Long handlers may call this to keep their lease; `run_one` already does it every minute.
    pub async fn heartbeat(&self, job: &Job) -> sqlx::Result<()> {
        sqlx::query("update job set locked_until = now() + make_interval(secs => $1) where id = $2 and locked_by = $3")
            .bind(LEASE_SECONDS)
            .bind(job.id)
            .bind(&self.worker_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|h| h.trim().to_string())
        })
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

/// A handler failure. `type_name` is what `last_error` starts with, matching the Python class
/// names (`JobError`, `PermanentJobError`, or the exception type a handler hit, e.g. `ValueError`).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{type_name}: {message}")]
pub struct JobError {
    pub type_name: String,
    pub message: String,
    /// A retry cannot help (bad input): the job goes straight to dead.
    pub permanent: bool,
    /// Not this job's failure: something it needs is not ready yet. It runs again after
    /// [`WAIT_SECONDS`] ([`storage_wait_seconds`] for a full disk, [`BUSY_SECONDS`] for a busy document) without
    /// spending an attempt.
    pub waits: bool,
}

impl JobError {
    pub fn retry(message: impl Into<String>) -> JobError {
        JobError {
            type_name: "JobError".into(),
            message: message.into(),
            permanent: false,
            waits: false,
        }
    }

    pub fn permanent(message: impl Into<String>) -> JobError {
        JobError {
            type_name: "PermanentJobError".into(),
            message: message.into(),
            permanent: true,
            waits: false,
        }
    }

    /// A retryable error with a chosen type name.
    pub fn typed(type_name: &str, message: impl Into<String>) -> JobError {
        JobError {
            type_name: type_name.into(),
            message: message.into(),
            permanent: false,
            waits: false,
        }
    }

    /// The `last_error` text: `"<Type>: <message>"`, at most 500 characters.
    pub fn text(&self) -> String {
        self.to_string().chars().take(500).collect()
    }
}

impl From<crate::Error> for JobError {
    fn from(e: crate::Error) -> Self {
        use crate::Error as E;
        if let E::Db(sqlx::Error::Database(d)) = &e
            && d.constraint() == Some(PARTITION_BOUND)
        {
            return JobError {
                waits: true,
                ..JobError::typed(
                    "PartitionPendingError",
                    "some samples are dated on or after the day the wearable samples are being split by month: \
                     the import runs again in an hour",
                )
            };
        }
        if let E::SchemaNewer(_) = &e {
            return JobError {
                waits: true,
                ..JobError::typed(SCHEMA_NEWER, e.to_string())
            };
        }
        // nor is a document that another change holds
        if let E::DocumentBusy(_) = &e {
            return JobError {
                waits: true,
                ..JobError::typed(
                    BUSY,
                    "another change holds a document that this import needs: the import runs again in a minute",
                )
            };
        }
        // a full disk is not this job's failure: it keeps its attempts, and so the file it names
        if let Some(full) = Full::of(&e) {
            full.log();
            return JobError {
                waits: true,
                ..JobError::typed(STORAGE_FULL, format!("{full}. {}", crate::storage::RUNS_AGAIN))
            };
        }
        let type_name = match &e {
            E::PartitionState(_) | E::SchemaNewer(_) => "RuntimeError",
            E::AccessDenied { .. } => "AccessDenied",
            E::Review(_) => "ReviewError",
            E::Lifecycle(_) => "LifecycleError",
            E::Provenance(_) => "ProvenanceError",
            E::Upload(_) => "UploadError",
            E::Invalid(_) | E::BadRequest(_) | E::Coded(_) | E::DateRange { .. } => "ValueError",
            E::WearableIngestDenied { .. } => "WearableIngestDenied",
            E::NotFound(_) => "LookupError",
            E::Db(_) | E::DocumentBusy(_) => "DBAPIError",
            E::Io(_) => "OSError",
            E::Json(_) => "JSONDecodeError",
            E::Other(_) | E::Lock(_) | E::AuditUncheckable(_) | E::Key(_) | E::RestoreLoss(_) => "RuntimeError",
            E::NotImplemented(_) => "NotImplementedError",
        };
        let permanent = matches!(e, E::NotImplemented(_) | E::WearableIngestDenied { .. });
        JobError {
            permanent,
            ..JobError::typed(type_name, e.to_string())
        }
    }
}

impl From<sqlx::Error> for JobError {
    fn from(e: sqlx::Error) -> Self {
        crate::Error::Db(e).into()
    }
}

pub type HandlerResult = Result<Option<Value>, JobError>;
pub type Handler = fn(JobContext, Job) -> BoxFuture<'static, HandlerResult>;

static HANDLERS: LazyLock<RwLock<HashMap<String, Handler>>> = LazyLock::new(|| RwLock::new(HashMap::new()));

/// Register the handler of one job kind. A second, different handler for the same kind is a bug.
pub fn register_handler(kind: &str, handler: Handler) {
    if let Ok(mut m) = HANDLERS.write()
        && let Some(prev) = m.insert(kind.to_string(), handler)
        && !std::ptr::fn_addr_eq(prev, handler)
    {
        tracing::error!(kind, "two handlers registered for one job kind; the last one wins");
    }
}

pub fn handler_for(kind: &str) -> Option<Handler> {
    HANDLERS.read().ok().and_then(|m| m.get(kind).copied())
}

/// What a job kind does when [`reap_expired`] ends one of its jobs: it runs in the transaction that marks the job
/// `failed`, after the mark, so either both happen or neither. It does not wait for the job's item.
pub type LostHook = for<'c> fn(&'c mut PgConnection, &'c Job) -> BoxFuture<'c, sqlx::Result<()>>;

static LOST_HOOKS: LazyLock<RwLock<HashMap<String, LostHook>>> = LazyLock::new(|| RwLock::new(HashMap::new()));

pub fn register_lost_hook(kind: &str, hook: LostHook) {
    if let Ok(mut m) = LOST_HOOKS.write() {
        m.insert(kind.to_string(), hook);
    }
}

fn lost_hook_for(kind: &str) -> Option<LostHook> {
    LOST_HOOKS.read().ok().and_then(|m| m.get(kind).copied())
}

pub fn registered_kinds() -> Vec<String> {
    let mut v: Vec<String> = HANDLERS.read().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    v.sort();
    v
}

// --------------------------------------------------------------------- queue ----

#[derive(Debug, Clone)]
pub struct EnqueueOptions<'a> {
    pub queue: &'a str,
    pub dedupe_key: Option<&'a str>,
    pub priority: i16,
    pub run_after: Option<DateTime<Utc>>,
    pub max_attempts: i32,
}

impl Default for EnqueueOptions<'_> {
    fn default() -> Self {
        EnqueueOptions {
            queue: "core",
            dedupe_key: None,
            priority: 5,
            run_after: None,
            max_attempts: 5,
        }
    }
}

impl<'a> EnqueueOptions<'a> {
    pub fn dedupe(key: &'a str) -> Self {
        EnqueueOptions {
            dedupe_key: Some(key),
            ..Default::default()
        }
    }
}

/// Add a job in the caller's transaction. Returns its id, or None when a queued or running job
/// with the same dedupe_key exists already. Payloads carry ids only, never document content.
pub async fn enqueue(
    conn: &mut PgConnection,
    kind: &str,
    payload: &Value,
    opts: EnqueueOptions<'_>,
) -> sqlx::Result<Option<i64>> {
    let id: Option<i64> = sqlx::query_scalar(
        "insert into job (queue, kind, payload, dedupe_key, priority, run_after, max_attempts) \
         values ($1, $2, $3, $4, $5, coalesce($6, now()), $7) \
         on conflict (dedupe_key) where state in ('queued', 'running') do nothing returning id",
    )
    .bind(opts.queue)
    .bind(kind)
    .bind(payload)
    .bind(opts.dedupe_key)
    .bind(opts.priority)
    .bind(opts.run_after)
    .bind(opts.max_attempts)
    .fetch_optional(&mut *conn)
    .await?;
    if id.is_some() {
        sqlx::query("select pg_notify('ownhealth_job', $1)")
            .bind(opts.queue)
            .execute(conn)
            .await?;
    }
    Ok(id)
}

/// The dedupe key of the job [`enqueue_after_commit`] adds behind a running one.
pub const FOLLOW_UP_SUFFIX: &str = ":next";

/// Make sure a job with `key` runs after the caller's transaction commits, so it reads what the
/// caller wrote. A queued job with the key is enough: it is held (`for update`) so no worker claims
/// it before the commit. A running job may already have read the old rows, so it is never enough:
/// one follow-up waits behind it (`key` + [`FOLLOW_UP_SUFFIX`]), held the same way when queued.
/// When both are running, the job is added with no key.
pub async fn enqueue_after_commit(conn: &mut PgConnection, kind: &str, payload: &Value, key: &str) -> sqlx::Result<()> {
    let follow_up = format!("{key}{FOLLOW_UP_SUFFIX}");
    for k in [key, follow_up.as_str()] {
        if enqueue(&mut *conn, kind, payload, EnqueueOptions::dedupe(k))
            .await?
            .is_some()
        {
            return Ok(());
        }
        // skip locked: a job a worker is claiming right now counts as running
        let held: Option<i64> =
            sqlx::query_scalar("select id from job where dedupe_key = $1 and state = 'queued' for update skip locked")
                .bind(k)
                .fetch_optional(&mut *conn)
                .await?;
        if held.is_some() {
            return Ok(());
        }
    }
    enqueue(conn, kind, payload, EnqueueOptions::default()).await?;
    Ok(())
}

/// Queue a re-derivation of `profile_id`'s stored results for after the caller's transaction commits.
pub async fn enqueue_rederivation(conn: &mut PgConnection, profile_id: Uuid) -> sqlx::Result<()> {
    enqueue_after_commit(
        conn,
        "normalize.rederive",
        &json!({"profile_id": profile_id.to_string()}),
        &format!("normalize.rederive:identity:{profile_id}"),
    )
    .await
}

/// Queue one more re-derivation of `profile_id` when one is queued or running. Call it after the
/// caller locked the row it replaces: a running one that already listed that row waits for it, then
/// skips it, and never sees the row that takes its place (issue 572). One that was done before has
/// judged the old row, so nothing is queued then. The caller holds the profile since it judged the new
/// row (`FOR KEY SHARE` or stronger), so no correction of sex or birth date commits in between.
pub async fn follow_rederivation(conn: &mut PgConnection, profile_id: Uuid) -> sqlx::Result<()> {
    let pending: bool = sqlx::query_scalar(
        "select exists (select 1 from job where state in ('queued', 'running') and kind = 'normalize.rederive' \
         and coalesce(payload->>'profile_id', $1) = $1)",
    )
    .bind(profile_id.to_string())
    .fetch_one(&mut *conn)
    .await?;
    if pending {
        enqueue_rederivation(conn, profile_id).await?;
    }
    Ok(())
}

/// Reserved by `sources::enqueue_grant_poll` for the previous poll of a reconnected source.
pub const PREVIOUS_POLL_SUFFIX: &str = ":previous";

/// Claim the next ready job on `queue` (optionally only these kinds) with SKIP LOCKED. A source
/// poll that follows a previous job waits through any retries of that job. A process older than the
/// database's schema claims nothing: its rules are not the ones in force, so the job stays queued, with
/// its attempts, for a worker of the current version (#520).
pub async fn claim(pool: &PgPool, queue: &str, worker_id: &str, kinds: Option<&[String]>) -> sqlx::Result<Option<Job>> {
    let known = crate::migrate::known_versions().map_err(|e| sqlx::Error::Protocol(e.0))?;
    sqlx::query_as(
        "with next as (select j.id from job j where j.queue = $1 and j.state = 'queued' and j.run_after <= now() \
         and ($4::text[] is null or j.kind = any($4::text[])) \
         and (j.kind <> 'source.poll' or not exists (select 1 from job previous \
           where previous.dedupe_key = j.dedupe_key || $5 and previous.state in ('queued', 'running'))) \
         and not exists (select 1 from schema_migrations m where m.version <> all($6)) \
         order by j.priority, j.id for update of j skip locked limit 1) \
         update job set state = 'running', attempts = attempts + 1, locked_by = $2, \
         locked_until = now() + make_interval(secs => $3) from next where job.id = next.id \
         returning job.id, job.queue, job.kind, job.payload, job.attempts, job.max_attempts, job.dedupe_key",
    )
    .bind(queue)
    .bind(worker_id)
    .bind(LEASE_SECONDS)
    .bind(kinds)
    .bind(PREVIOUS_POLL_SUFFIX)
    .bind(known)
    .fetch_optional(pool)
    .await
}

/// Mark the job done, only while `worker_id` still holds its lease. False when the lease was lost.
///
/// A FHIR, C-CDA or Apple Health import whose `result` names a document, and that has not let its file go yet, queues
/// the removal of the file here: the document can have moved away while the job kept the file. When something holds
/// that removal, this is an error and the job stays running. Its import is saved, so [`reap_expired`] ends it as done
/// once the lease is over. That pass asks for the document too, so a job whose result names none queues nothing.
pub async fn complete(pool: &PgPool, job: &Job, worker_id: &str, result: Option<&Value>) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let payload: Option<Value> = sqlx::query_scalar(
        "update job set state = 'done', finished_at = now(), locked_by = null, locked_until = null, \
         result = $3, last_error = null where id = $1 and locked_by = $2 and state = 'running' returning payload",
    )
    .bind(job.id)
    .bind(worker_id)
    .bind(result)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(payload) = payload else {
        tx.rollback().await?;
        tracing::warn!(job = job.id, kind = %job.kind, "lease lost before it finished, result dropped");
        return Ok(false);
    };
    // the row says whether the file was let go: the job in hand is as it was when it was claimed
    let saved = result.is_some_and(|r| r["document_id"].is_string());
    if saved && LETS_ITS_FILE_GO.contains(&job.kind.as_str()) && payload.get("upload_released").is_none() {
        sqlx::query("set local lock_timeout = '500ms'")
            .execute(&mut *tx)
            .await?;
        let ended = Job { payload, ..job.clone() };
        release_dead_job_files(&mut tx, &ended).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Record a failure while `worker_id` holds the lease. Returns the new state: `queued` (retry
/// later), `dead`, `failed` (terminal, waiting for a maintenance pass to queue its file removals or
/// to file its `job_failed` item, as when somebody holds its document), or `lost` when another worker or
/// the reaper has the job now.
pub async fn fail(pool: &PgPool, job: &Job, err: &JobError, worker_id: &str) -> sqlx::Result<&'static str> {
    let mut tx = pool.begin().await?;
    let state = record_failure(&mut tx, job, err, Guard::Worker(worker_id)).await?;
    tx.commit().await?;
    // `lost` too: an import that recorded its own end in its transaction ([`JobContext::record_wait`]) is no longer
    // this worker's, and its item is owed all the same
    if !["failed", "lost"].contains(&state) {
        return Ok(state);
    }
    let ended = end_failed(pool, job.id).await;
    Ok(ended.filter(|_| state == "failed").unwrap_or(state))
}

/// Who ends a job, and so which row it may end.
enum Guard<'a> {
    Worker(&'a str),
    Expired,
    /// [`end_failed`], for a job whose failure is recorded and whose item is not filed yet.
    Owed,
}

impl Guard<'_> {
    /// The condition on the job's row, with the worker as `$3`.
    fn sql(&self) -> (&'static str, Option<&str>) {
        match self {
            Guard::Worker(w) => ("state = 'running' and locked_by = $3", Some(w)),
            Guard::Expired => ("state = 'running' and locked_until < now() and $3::text is null", None),
            Guard::Owed => ("state = 'failed' and $3::text is null", None),
        }
    }
}

/// The error to record for `err`: its own, or the end of the wait of a job that is too old to wait any longer, for
/// space ([`STORAGE_WAIT_DAYS`], imports only) or for a busy document ([`BUSY_WAIT_DAYS`]).
async fn wait_or_end(conn: &mut PgConnection, job: &Job, err: &JobError) -> sqlx::Result<JobError> {
    let days = match err.type_name.as_str() {
        STORAGE_FULL if is_import(&job.kind) => STORAGE_WAIT_DAYS,
        BUSY => BUSY_WAIT_DAYS,
        _ => return Ok(err.clone()),
    };
    let over: Option<bool> =
        sqlx::query_scalar("select created_at < now() - make_interval(days => $2) from job where id = $1")
            .bind(job.id)
            .bind(days)
            .fetch_optional(conn)
            .await?;
    if over != Some(true) {
        return Ok(err.clone());
    }
    if err.type_name == BUSY {
        // not permanent: a job can be old for another reason, such as a full disk, and then it still has its attempts
        return Ok(JobError::typed(
            BUSY_WAIT_OVER,
            "another change still holds a document that this import needs, more than a day after the import was added",
        ));
    }
    let full = err.message.trim_end_matches(crate::storage::RUNS_AGAIN);
    Ok(JobError {
        permanent: true,
        ..JobError::typed(STORAGE_WAIT_OVER, format!("{full}{}", crate::storage::GAVE_UP))
    })
}

/// Whether the last `import.pdf` of a document ended because it waited too long for space
/// ([`STORAGE_WAIT_OVER`]). Its document is there and unread, so the same file has to start the import
/// again. The review item leads to the job, because no index finds a job by its document. A job whose item
/// could not be filed stays `failed` until [`reap_expired`] files it, so the item is missing only that long.
/// The items of other kinds, such as a later OCR job, say nothing about the import.
///
/// A PDF of a clinical archive starts again only for the archive's own intake (`from_archive`). For every other
/// way in the answer is false, as for an import that did not end this way. `own_job` is the import that the
/// caller has just queued: it does not count as a newer one.
pub(crate) async fn pdf_import_stopped_waiting(
    conn: &mut PgConnection,
    document_id: Uuid,
    from_archive: bool,
    own_job: Option<i64>,
) -> sqlx::Result<bool> {
    let ended: Vec<Option<String>> = sqlx::query_scalar(
        "select r.payload->>'job_id' from review_item r join document d on d.id = r.document_id \
         where r.document_id = $1 and r.kind = 'job_failed' and r.payload->>'kind' = 'import.pdf' \
           and ($2 or d.flags->'archive_source' is distinct from 'true'::jsonb)",
    )
    .bind(document_id)
    .bind(from_archive)
    .fetch_all(&mut *conn)
    .await?;
    let Some(last) = ended.iter().flatten().filter_map(|id| id.parse::<i64>().ok()).max() else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "select exists (select 1 from job where id = $1 and kind = 'import.pdf' and state in ('dead', 'failed') \
           and starts_with(last_error, $3::text || ':')) \
         and not exists (select 1 from job where id > $1 and kind = 'import.pdf' and payload->>'document_id' = $2 \
           and id is distinct from $4)",
    )
    .bind(last)
    .bind(document_id.to_string())
    .bind(STORAGE_WAIT_OVER)
    .bind(own_job)
    .fetch_one(conn)
    .await
}

/// Whether a new run of a job that imports a stored file again (after a move, or after a retraction of another
/// export) would find nothing to do: the document is marked imported, no longer active, or on another profile than
/// the job names. An import writes the mark with its readings, so the document says it and the job's result does not:
/// a job that a stopped worker left has none, and ends as done without one.
///
/// A document answers only for the import that stores documents of its type ([`crate::documents::stored_job`]). The
/// import refuses every other one before it looks at anything else, so such a job has failed, whatever the mark of
/// another import, the status or the profile of that document say.
///
/// An import that is still open holds the document, so its row is asked for first and the mark is read by a
/// statement of its own, which sees what the import committed. Who holds the row when the lease is over keeps the job
/// running until a later pass; `ownhealth queue-health` shows it as expired meanwhile.
///
/// Known limit: a retraction of another export clears the mark. When that happens after the import and before the
/// job ends, a job on its last attempt ends dead although its import was saved. The retraction queued the next import.
async fn stored_file_is_done(conn: &mut PgConnection, job: &Job) -> sqlx::Result<bool> {
    let Ok(doc) = job.uuid("document_id") else {
        return Ok(false);
    };
    // only the answer is needed, so the lock and its time limit end with this savepoint
    let mut look = conn.begin().await?;
    sqlx::query("set local lock_timeout = '500ms'")
        .execute(&mut *look)
        .await?;
    let held = try_share_document(&mut look, doc).await.map_err(database_error)?;
    let queued_for = job.str("profile_id").and_then(|p| Uuid::parse_str(p).ok());
    let answer: Option<(String, bool)> = sqlx::query_as(
        "select mime, status <> 'active' or coalesce(jsonb_typeof(flags->'import') = 'object', false) \
           or ($2::uuid is not null and profile_id is distinct from $2) from document where id = $1",
    )
    .bind(doc)
    .bind(queued_for)
    .fetch_optional(&mut *look)
    .await?;
    look.rollback().await?;
    if !held && answer.is_some() {
        return Err(sqlx::Error::Protocol(format!(
            "the document of job {} is in use, so whether it was imported is not known yet",
            job.id
        )));
    }
    let own = |mime: &str| crate::documents::stored_job(mime) == Some(job.kind.as_str());
    Ok(answer.is_some_and(|(mime, done)| own(&mime) && done))
}

/// Ends `job` as done when its import was saved, and says whether it did. The one rule for it: whoever is about to
/// record or to report that a job failed asks here. `dead`: the job would not run again.
///
/// For a stored file, a worker gets no answer here: somebody can hold the document for long, and the worker's error
/// must not wait for that. It is recorded first, and [`end_failed`] asks once it holds the document.
async fn end_saved(conn: &mut PgConnection, job: &Job, dead: bool, guard: &Guard<'_>) -> sqlx::Result<bool> {
    // An upload's import commits its entries and the job's result in one transaction. A replacement worker
    // or the final-attempt reaper can acknowledge that receipt even after the original lease ends.
    let export = EXPORT_ZIPS.iter().find(|(kind, _)| *kind == job.kind);
    let reads_again = job.str("document_id").is_some_and(|id| !id.is_empty());
    let saved = match export {
        // a job of a stored file: its document says whether the import is complete
        _ if reads_again && (export.is_some() || MARKS_ITS_FILE.contains(&job.kind.as_str())) => {
            let asks = dead && !matches!(guard, Guard::Worker(_));
            (asks && stored_file_is_done(&mut *conn, job).await?).then_some("true")
        }
        // an earlier attempt runs again, answers from its result and lets go of its ZIP
        Some((_, saved)) => dead.then_some(*saved),
        None => SAVES_ITS_RESULT
            .contains(&job.kind.as_str())
            .then_some("result->>'document_id' is not null"),
    };
    let Some(saved) = saved else {
        return Ok(false);
    };
    let (guard_sql, worker) = guard.sql();
    let ended = sqlx::query(sqlx::AssertSqlSafe(format!(
        "update job set state = 'done', finished_at = now(), locked_by = null, locked_until = null,
         last_error = null where id = $1 and {saved} and $2::text = kind and {guard_sql}"
    )))
    .bind(job.id)
    .bind(&job.kind)
    .bind(worker)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if ended == 0 {
        return Ok(false);
    }
    // While the job ran, it kept its file from every removal, and one that skipped the file then does not
    // come back: that of a document which moved away meanwhile, or the one an export's import queues for
    // its ZIP after its commit. The removal reads the holders again, so a file that a document names stays.
    // An error here leaves the job as it was, for the next pass.
    sqlx::query("set local lock_timeout = '500ms'")
        .execute(&mut *conn)
        .await?;
    release_dead_job_files(&mut *conn, job).await?;
    sqlx::query("reset lock_timeout").execute(&mut *conn).await?;
    Ok(true)
}

/// Whether somebody was told that `job` failed: it is `dead`, or `failed` with its `job_failed` item on file, and
/// has no saved import. A `failed` job without an item is not reported: when its import is still saved, the pass that
/// would file the item ends the job as done. An import asks this as its last step before the commit, so what a person
/// read stays true.
///
/// The answer holds until the commit only when the caller holds what [`end_failed`] asks for before it files the item:
/// the document of a stored file, or the row of the job.
pub async fn reported_as_failed(conn: &mut PgConnection, job: &Job) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from job j where j.id = $1 and j.kind = $2 and j.result->>'document_id' is null \
           and (j.state = 'dead' or (j.state = 'failed' and exists (select 1 from review_item r \
             where r.kind = 'job_failed' and r.payload->>'job_id' = j.id::text))))",
    )
    .bind(job.id)
    .bind(&job.kind)
    .fetch_one(conn)
    .await
}

async fn record_failure(
    conn: &mut PgConnection,
    job: &Job,
    err: &JobError,
    guard: Guard<'_>,
) -> sqlx::Result<&'static str> {
    let err = &wait_or_end(&mut *conn, job, err).await?;
    let dead = !err.waits && (job.attempts >= job.max_attempts || err.permanent);
    if end_saved(&mut *conn, job, dead, &guard).await? {
        return Ok("done");
    }
    let (guard_sql, worker) = guard.sql();
    let text = err.text();
    if !dead {
        // a wait gives back the attempt the claim took; a worker of the current version can take a job an
        // older one gave back at once, and the older one claims none
        let (backoff, given_back) = if err.waits {
            let wait = match err.type_name.as_str() {
                SCHEMA_NEWER => 0.0,
                STORAGE_FULL => storage_wait_seconds(job.id),
                BUSY => BUSY_SECONDS + job.id.rem_euclid(BUSY_SPREAD_SECONDS) as f64,
                _ => WAIT_SECONDS,
            };
            (wait, 1)
        } else {
            (2f64.powi(job.attempts) * BACKOFF_BASE_SECONDS, 0)
        };
        let n = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update job set state = 'queued', locked_by = null, locked_until = null, last_error = $2, \
             run_after = clock_timestamp() + make_interval(secs => $4), attempts = attempts - $5 \
             where id = $1 and {guard_sql}"
        )))
        .bind(job.id)
        .bind(&text)
        .bind(worker)
        .bind(backoff)
        .bind(given_back)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        return Ok(if n > 0 { "queued" } else { "lost" });
    }
    // What the end still owes comes in a transaction of its own ([`end_failed`]): the item waits for the profile and
    // the document, and an import that holds them can be about to write to this row.
    let n = sqlx::query(sqlx::AssertSqlSafe(format!(
        "update job set state = 'failed', finished_at = now(), locked_by = null, locked_until = null, \
         last_error = $2 where id = $1 and {guard_sql}"
    )))
    .bind(job.id)
    .bind(&text)
    .bind(worker)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(if n > 0 { "failed" } else { "lost" })
}

/// `value` when it is a uuid of a row in `table`, else None: a payload is not trusted for an FK.
async fn existing_id(conn: &mut PgConnection, table: &str, value: Option<&Value>) -> sqlx::Result<Option<Uuid>> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let text = match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let Ok(uid) = Uuid::parse_str(&text) else {
        return Ok(None);
    };
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select id from {table} where id = $1")))
        .bind(uid)
        .fetch_optional(conn)
        .await
}

/// The rows that the item of a failed job refers to, as far as they still exist.
struct ItemRows {
    household: Option<Uuid>,
    profile: Option<Uuid>,
    document: Option<Uuid>,
}

/// Finds the rows that the payload `p` names for its item, and holds the profile and then the document until the
/// transaction ends. The item refers to both, and PostgreSQL may check either first: a restored database can check
/// them in another order than a new one. The lock order wants the profile first. A profile that was deleted meanwhile
/// is left out, and so is its document, which is asked for after the wait. The document is held `for share`: no
/// import of it is open then, so what the last one saved can be read.
async fn lock_item_rows(conn: &mut PgConnection, p: &Value) -> crate::Result<ItemRows> {
    let mut profile = existing_id(&mut *conn, "profile", p.get("profile_id")).await?;
    if let Some(id) = profile
        && !lock_profile(&mut *conn, id, RowMode::KeyShare).await?
    {
        profile = None;
    }
    let mut document = existing_id(&mut *conn, "document", p.get("document_id")).await?;
    if let Some(id) = document
        && !lock_document(&mut *conn, id, RowMode::Share).await?.taken()
    {
        document = None;
    }
    let mut household = existing_id(&mut *conn, "household", p.get("household_id")).await?;
    for (table, id) in [("profile", profile), ("document", document)] {
        if household.is_none()
            && let Some(id) = id
        {
            let sql = format!("select household_id from {table} where id = $1");
            household = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
        }
    }
    Ok(ItemRows {
        household,
        profile,
        document,
    })
}

async fn try_job_failed_item(conn: &mut PgConnection, job: &Job, error: &str, rows: &ItemRows) -> crate::Result<()> {
    // In a savepoint: the job has ended either way, and one bad insert must not roll back the removals of its files.
    // The caller leaves a job without its item `failed`.
    let mut sp = conn.begin().await?;
    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from review_item where kind = 'job_failed' and payload->>'job_id' = $1)",
    )
    .bind(job.id.to_string())
    .fetch_one(&mut *sp)
    .await?;
    if exists {
        sp.commit().await?;
        return Ok(());
    }
    let p = &job.payload;
    let item = ReviewItemIn {
        kind: "job_failed".into(),
        household_id: rows.household,
        profile_id: rows.profile,
        document_id: rows.document,
        payload: json!({
            "job_id": job.id,
            "kind": job.kind,
            "attempts": job.attempts,
            "error": error,
            "payload_document_id": p.get("document_id").cloned().unwrap_or(Value::Null),
        }),
        ..ReviewItemIn::default()
    };
    create_item(&mut sp, &item).await?;
    sp.commit().await?;
    Ok(())
}

/// Whether the item of an ended job is on file now.
async fn job_failed_item(conn: &mut PgConnection, job: &Job, error: &str, rows: &ItemRows) -> bool {
    match try_job_failed_item(conn, job, error, rows).await {
        Ok(()) => true,
        Err(e) => {
            tracing::error!(job = job.id, error = %e, "could not file its job_failed item; keeping it for cleanup retry");
            false
        }
    }
}

fn needs_file_release(job: &Job) -> bool {
    let removal = [crate::blobs::HOLD_JOB, crate::blobs::REMOVE_UPLOAD_JOB].contains(&job.kind.as_str());
    !removal && !crate::blobs::job_files(&job.payload).is_empty()
}

/// A job that ended, dead or with its import saved, and that named files ([`crate::blobs::JOB_BLOB_SHAPES`])
/// let them go: queue their removal in the transaction that ends it
/// ([`crate::blobs::queue_dead_job_removals`]). While it waited or ran it kept them from every removal, and
/// one that skipped them then (a document's move, a profile deletion) does not come back. Errors propagate so
/// a job cannot end without its cleanup being queued.
async fn release_dead_job_files(conn: &mut PgConnection, job: &Job) -> sqlx::Result<()> {
    if !needs_file_release(job) {
        return Ok(());
    }
    let p = &job.payload;
    let Some(profile) = p
        .get("profile_id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return Ok(());
    };
    let named = p
        .get("household_id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok());
    let household = match named {
        Some(h) => h,
        None => sqlx::query_scalar("select household_id from profile where id = $1")
            .bind(profile)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or_default(),
    };
    crate::blobs::queue_dead_job_removals(conn, household, profile, p)
        .await
        .map_err(database_error)
}

fn database_error(error: crate::Error) -> sqlx::Error {
    match error {
        crate::Error::Db(db) => db,
        other => sqlx::Error::Protocol(other.to_string()),
    }
}

/// Do what the end of the `failed` job `id` still owes, in one transaction of its own. An import can outlive its lease
/// and be saved after the failure was recorded: then the job is done and has no item ([`end_saved`]). Else queue the
/// removals of its files, file its `job_failed` item with its last error unless it has one, and make it `dead`.
///
/// Returns the state it ended in, or None when something is still owed: the job stays `failed` for the next pass. A
/// removal queued a second time folds into the first, or finds the file gone or held.
///
/// The rows of the item come before the job's row, as in an import that holds its document and then saves its answer on
/// its job. So whoever waits here for that import holds nothing that the import can ask for.
///
/// No wait for a row is longer than 500 ms. A late import or a slow upload can hold the document for minutes, and the
/// caller is a worker that takes no other job meanwhile, or a pass of [`reap_expired`] with more jobs to end.
async fn end_failed(pool: &PgPool, id: i64) -> Option<&'static str> {
    match try_end_failed(pool, id).await {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(job = id, %error, "could not finish a failed job; keeping it for the next pass");
            None
        }
    }
}

async fn try_end_failed(pool: &PgPool, id: i64) -> sqlx::Result<Option<&'static str>> {
    let mut tx = pool.begin().await?;
    let payload: Option<Value> = sqlx::query_scalar("select payload from job where id = $1 and state = 'failed'")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(payload) = payload else {
        return Ok(None);
    };
    sqlx::query("set local lock_timeout = '500ms'")
        .execute(&mut *tx)
        .await?;
    let rows = lock_item_rows(&mut tx, &payload).await.map_err(database_error)?;
    // another pass may have ended it during the wait, or be doing it now
    let Some(job) = sqlx::query_as::<_, Job>(
        "select id, queue, kind, payload, attempts, max_attempts, dedupe_key from job \
         where id = $1 and state = 'failed' for update skip locked",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let error: Option<String> = sqlx::query_scalar("select last_error from job where id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if end_saved(&mut tx, &job, true, &Guard::Owed).await? {
        tx.commit().await?;
        return Ok(Some("done"));
    }
    // each in a savepoint: the person learns of the failure also while a removal is owed, and the files go also while
    // the item is
    let mut sp = tx.begin().await?;
    let released = match release_dead_job_files(&mut sp, &job).await {
        Ok(()) => {
            sp.commit().await?;
            true
        }
        Err(error) => {
            sp.rollback().await?;
            tracing::warn!(job = id, %error, "could not queue dead job file removals; keeping them for the next pass");
            false
        }
    };
    let filed = job_failed_item(&mut tx, &job, error.as_deref().unwrap_or(""), &rows).await;
    let ended = released && filed;
    if ended {
        sqlx::query("update job set state = 'dead', finished_at = coalesce(finished_at, now()) where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(ended.then_some("dead"))
}

/// Retry what is owed for terminal jobs left in `failed` ([`end_failed`]), each in its own transaction, so one that
/// stays owed does not block the others.
async fn finalize_failed_jobs(pool: &PgPool) -> sqlx::Result<usize> {
    let ids: Vec<i64> = sqlx::query_scalar("select id from job where state = 'failed' order by id")
        .fetch_all(pool)
        .await?;
    let mut finalized = 0;
    for id in ids {
        if end_failed(pool, id).await.is_some() {
            finalized += 1;
        }
    }
    Ok(finalized)
}

/// Running jobs whose lease ran out (the worker died, e.g. OOM) count as a failed attempt, so a
/// job that keeps killing its worker ends dead with a job_failed item instead of looping forever.
/// The kind of a job that ends dead here can queue its repair ([`register_lost_hook`]).
/// Also retries finalization for terminal jobs left in `failed`, whose file removals or review item are
/// still owed. Each job runs in its own transaction so removal-key locks are never retained across jobs.
///
/// A late import can hold the document of its job for minutes. The pass gives up its wait after a moment
/// ([`end_failed`]) and leaves the job `failed`, so a later pass files its item.
pub async fn reap_expired(pool: &PgPool) -> sqlx::Result<usize> {
    // a cleanup pass that cannot run leaves the expired leases to be reaped all the same
    let mut reaped = match finalize_failed_jobs(pool).await {
        Ok(n) => n,
        Err(error) => {
            tracing::warn!(%error, "finishing failed jobs failed");
            0
        }
    };
    let ids: Vec<i64> =
        sqlx::query_scalar("select id from job where state = 'running' and locked_until < now() order by id")
            .fetch_all(pool)
            .await?;
    let err = JobError::retry("lease expired: the worker died mid-job");
    for id in ids {
        let mut tx = pool.begin().await?;
        let Some(job) = sqlx::query_as::<_, Job>(
            "select id, queue, kind, payload, attempts, max_attempts, dedupe_key from job \
             where id = $1 and state = 'running' and locked_until < now() for update skip locked",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            tx.rollback().await?;
            continue;
        };
        // one job that cannot be recorded leaves the others to this pass: it stays expired for the next
        let recorded: sqlx::Result<&'static str> = async {
            let state = record_failure(&mut tx, &job, &err, Guard::Expired).await?;
            match lost_hook_for(&job.kind) {
                // `failed` is final: what makes it `dead` calls no hook
                Some(hook) if state == "failed" => hook(&mut tx, &job).await?,
                _ => {}
            }
            Ok(state)
        }
        .await;
        let state = match recorded {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(job = job.id, %error, "reaping an expired job failed");
                tx.rollback().await?;
                continue;
            }
        };
        tx.commit().await?;
        reaped += 1;
        if state == "failed" {
            end_failed(pool, job.id).await;
        }
    }
    Ok(reaped)
}

/// The volume a job waited for, from the `last_error` that [`JobError::from`] writes for a full disk.
fn waited_for(last_error: &str) -> Option<Volume> {
    let message = last_error.strip_prefix(STORAGE_FULL)?.strip_prefix(": ")?;
    Volume::ALL
        .into_iter()
        .find(|v| message.starts_with(&format!("{}. ", Full::unmeasured(*v))))
}

/// The volume that is still full for an import that last waited for space, before its work starts: the one
/// its error names, because another full disk is no reason to hold it back. Only the blob store's volumes
/// can be measured. PostgreSQL tells about its own disk when it writes, so an import that waited for it
/// starts. An error that named no disk can mean either volume, so both are checked. A check that itself
/// fails on a full disk is an answer too; any other failure of it lets the work start.
async fn still_full(ctx: &JobContext, job: &Job) -> Option<Full> {
    if !is_import(&job.kind) {
        return None;
    }
    let last_error: sqlx::Result<Option<String>> = sqlx::query_scalar("select last_error from job where id = $1")
        .bind(job.id)
        .fetch_one(&ctx.pool)
        .await;
    let (temporary, documents) = match last_error {
        Ok(error) => match waited_for(error.as_deref()?)? {
            Volume::Temporary => (1, 0),
            Volume::Documents => (0, 1),
            Volume::Server => (1, 1),
            Volume::Database => return None,
        },
        Err(e) => return Full::find(&e),
    };
    match ctx.blobs.spaces() {
        Ok(spaces) => spaces.check(temporary, documents).err(),
        Err(e) => Full::find(&e),
    }
}

/// Claim and run one job. Returns the job it ran, or None when the queue was empty.
pub async fn run_one(ctx: &JobContext, queue: &str, kinds: Option<&[String]>) -> sqlx::Result<Option<Job>> {
    let Some(job) = claim(&ctx.pool, queue, &ctx.worker_id, kinds).await? else {
        return Ok(None);
    };
    let lease = {
        let (ctx, job) = (ctx.clone(), job.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_SECONDS));
            tick.tick().await;
            loop {
                tick.tick().await;
                if let Err(e) = ctx.heartbeat(&job).await {
                    tracing::error!(job = job.id, error = %e, "heartbeat failed");
                }
            }
        })
    };
    let outcome = match handler_for(&job.kind) {
        None => Err(JobError::permanent(format!("no handler for job kind {}", job.kind))),
        // A panic in a handler is a failed attempt, never a dead worker.
        Some(h) => match still_full(ctx, &job).await {
            Some(full) => Err(crate::Error::from(full).into()),
            None => match tokio::spawn(h(ctx.clone(), job.clone())).await {
                Ok(r) => r,
                Err(e) => Err(JobError::typed("RuntimeError", format!("handler panicked: {e}"))),
            },
        },
    };
    lease.abort();
    match outcome {
        Ok(result) => {
            complete(&ctx.pool, &job, &ctx.worker_id, result.as_ref()).await?;
        }
        Err(err) => {
            let state = fail(&ctx.pool, &job, &err, &ctx.worker_id).await?;
            if state != "done" && !(err.waits && state == "lost") {
                tracing::warn!(job = job.id, kind = %job.kind, state, error = %err.text(), "job failed");
            }
        }
    }
    Ok(Some(job))
}

/// Run jobs until the queue has none ready. For tests and the CLI.
pub async fn drain(ctx: &JobContext, queue: &str, limit: usize, kinds: Option<&[String]>) -> sqlx::Result<usize> {
    let mut n = 0;
    while n < limit && run_one(ctx, queue, kinds).await?.is_some() {
        n += 1;
    }
    Ok(n)
}

async fn newer_schema(pool: &PgPool) -> crate::Result<()> {
    let mut conn = pool.acquire().await?;
    crate::migrate::refuse_newer_schema(&mut conn).await
}

/// One worker: reap expired leases every minute, run jobs, sleep `poll_seconds` when idle.
pub async fn worker_loop(ctx: JobContext, queue: String, mut stop: watch::Receiver<bool>, poll_seconds: f64) {
    let mut last_reap: Option<tokio::time::Instant> = None;
    let poll = Duration::from_secs_f64(poll_seconds.max(0.05));
    while !*stop.borrow() {
        if last_reap.is_none_or(|t| t.elapsed() > Duration::from_secs(REAP_EVERY_SECONDS)) {
            if let Err(e) = reap_expired(&ctx.pool).await {
                tracing::error!(error = %e, "job reaper error");
            }
            if let Err(e) = newer_schema(&ctx.pool).await {
                tracing::warn!(error = %e, queue, "this worker takes no jobs");
            }
            last_reap = Some(tokio::time::Instant::now());
        }
        let ran = match run_one(&ctx, &queue, None).await {
            Ok(r) => r.is_some(),
            Err(e) => {
                tracing::error!(error = %e, "job loop error");
                false
            }
        };
        if !ran {
            tokio::select! {
                _ = stop.changed() => {}
                _ = tokio::time::sleep(poll) => {}
            }
        }
    }
}

/// `job_workers` workers per configured queue. Send `true` on the watch channel to stop them.
pub fn start_workers(ctx: &JobContext, stop: watch::Receiver<bool>) -> Vec<JoinHandle<()>> {
    let mut tasks = Vec::new();
    for queue in &ctx.settings.queues {
        for i in 0..ctx.settings.job_workers {
            let worker = JobContext {
                worker_id: format!("{}:{queue}:{i}", ctx.worker_id),
                ..ctx.clone()
            };
            tasks.push(tokio::spawn(worker_loop(
                worker,
                queue.clone(),
                stop.clone(),
                ctx.settings.job_poll_seconds,
            )));
        }
    }
    tasks
}
