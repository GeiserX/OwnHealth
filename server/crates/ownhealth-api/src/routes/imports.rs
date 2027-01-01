//! Lane I: `api/imports.py`. Uploads (PDF, image, Apple Health export.zip, FHIR bundle, OwnGenome
//! output) and the import jobs they start.
//!
//! ```text
//! POST /api/imports   multipart: profile, files (one or more), timezone (optional, the browser's IANA zone)
//! GET  /api/imports/review/{proposal_id}   inspect a queued AI-originated transfer
//! GET  /api/jobs      ?ids=1,2,3&profile=&limit=50   import jobs of the caller's profiles, newest first
//! ```
//!
//! `timezone` reads a CGM export's wall-clock times when the server has no `OWNHEALTH_TIMEZONE`, or one
//! Postgres does not know. An old name the tz database links to a current one (`Asia/Calcutta`) travels
//! as the current name; a zone still unknown travels as no zone, and the upload goes in all the same.
//! A CGM export uploaded again keeps the zone it was first read in; `timezone_reread=true` asks to read
//! it again in `timezone`, which then wins over `OWNHEALTH_TIMEZONE`.
//!
//! Files are spooled to disk while the form is read, then land in the blob store once the caller may
//! import on the profile; the dispatcher creates documents and enqueues each lane's import job.
//!
//! A job's `result` counts what its import brought or lists files a failed import left out. The result of a wearables import
//! ([`WEARABLE_JOBS`]) is shown only to a caller who may read wearables on that profile; anyone else
//! with a grant there sees the job with `result: null`. No result shows the digest of a device archive.
//! A document's job (PDF, C-CDA, FHIR, Apple Health) shows its filename, error and result on the terms of that document, where it is now
//! ([`jobs`]).

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use ownhealth_core::access::{accessible_profiles, get_profile};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::documents::import_transfer::review_details;
use ownhealth_core::documents::{
    StoredFile, dispatch_archive_upload, dispatch_classified_upload_in_zone, dispatch_classified_upload_rereading_zone,
};
use ownhealth_core::pyjson::row_to_json;
use ownhealth_core::storage::Volume;
use ownhealth_core::{Error, Runtime, ids, import_total};
pub use ownhealth_devices::WEARABLE_JOBS;
use ownhealth_genome::clinvar::is_minor_now;
use ownhealth_genome::ingest::{JOB as GENOME_JOB, error_for_a_minor, error_without_digest};
use ownhealth_mcp::review_shown::{JobReader, job_reader};
use serde_json::{Value, json};
use sqlx::PgConnection;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::Caller;
use crate::error::ApiError;
use crate::routes::auth::{Fail, R};
use crate::validate::{Errors, Params, param, pydantic_datetimes, uuid_path};

pub fn router() -> Router<Runtime> {
    Router::new()
        // uploads have no size cap, as in 0.1.1 (an Apple Health export runs to gigabytes)
        .route("/imports", post(upload).layer(DefaultBodyLimit::disable()))
        .route("/jobs", get(jobs))
        .route("/imports/review/{proposal_id}", get(transfer_review))
        .merge(super::archive::router())
}

async fn transfer_review(
    State(rt): State<Runtime>,
    Caller(principal): Caller,
    Path(proposal_id): Path<String>,
) -> R<([(header::HeaderName, &'static str); 1], Json<Value>)> {
    let proposal_id = uuid_path("proposal_id", &proposal_id)?;
    let mut tx = rt.pool.begin().await?;
    let details = review_details(&mut tx, &rt.blobs, &principal, proposal_id)
        .await?
        .ok_or_else(|| Error::NotFound("No such import proposal.".into()))?;
    tx.commit().await?;
    let mut response = json!({
        "proposal_id": details.proposal_id,
        "kind": details.kind,
        "bytes": details.bytes,
        "filename": crate::routes::documents::untrusted(Some(&details.filename), "filename"),
        "token_label": crate::routes::documents::untrusted(details.token_label.as_deref(), "token_label"),
    });
    if let Some(preview) = details.daily {
        response["daily"] = json!(preview);
    }
    Ok(([(header::CACHE_CONTROL, "private, no-store")], Json(response)))
}

/// A spooled upload part inside the request's locked [`ownhealth_core::blobs::SpoolDir`]: its own
/// file descriptor is closed right after writing, so even a 1,000-part batch uses O(1) descriptors
/// while staying protected from the spool sweep until the request finishes.
struct Spool {
    filename: String,
    path: std::path::PathBuf,
}

/// The profile the caller named resolved to another one between the files' hold and their filing.
fn profile_changed() -> Fail {
    Fail::Api(ApiError::new(
        StatusCode::CONFLICT,
        "profile_changed",
        "The profile changed during the upload. Upload the files again.",
    ))
}

/// A clinical archive upload from someone without both read scopes.
fn archive_scope() -> Fail {
    Error::access_denied(
        "insufficient_scope",
        "Clinical archive intake needs read:records and read:sensitive.",
    )
    .into()
}

fn bad_body() -> Fail {
    Fail::Api(ApiError::new(
        StatusCode::BAD_REQUEST,
        "bad_request",
        "There was an error parsing the body",
    ))
}

/// Starlette's MultiPartParser limits in 0.1.1: a non-file part holds at most 1 MiB, and a form has
/// at most 1000 file parts and 1000 other parts. File parts have no size cap.
const MAX_PART: usize = 1024 * 1024;
const MAX_PARTS: usize = 1000;

/// A non-file part's bytes, refused past [`MAX_PART`].
async fn read_capped(field: &mut axum::extract::multipart::Field<'_>) -> R<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(c) = field.chunk().await.map_err(|_| bad_body())? {
        if buf.len() + c.len() > MAX_PART {
            return Err(bad_body());
        }
        buf.extend_from_slice(&c);
    }
    Ok(buf)
}

pub(super) async fn spool(
    blobs: &BlobStore,
    field: &mut axum::extract::multipart::Field<'_>,
    mut out: tokio::fs::File,
) -> R<()> {
    let full = |e| Error::from(blobs.name_full(Volume::Temporary, e));
    // the upload is plaintext until the store takes it: readable by this user only (SpoolDir)
    while let Some(chunk) = field.chunk().await.map_err(|_| bad_body())? {
        out.write_all(&chunk).await.map_err(full)?;
    }
    out.flush().await.map_err(full)?;
    Ok(())
}

async fn upload(State(rt): State<Runtime>, caller: Caller, req: Request) -> R<Json<Value>> {
    let principal = &caller.0;
    let mut profile: Option<String> = None;
    let mut timezone: Option<String> = None;
    let mut archive = false;
    let mut reread = false;
    let spool_dir = rt.blobs.spool_dir().map_err(Error::from)?;
    let mut files: Vec<Spool> = Vec::new();
    // a body that is not multipart has neither field, which FastAPI reports as two missing fields
    if let Ok(mut form) = Multipart::from_request(req, &rt).await {
        let (mut file_parts, mut field_parts) = (0usize, 0usize);
        while let Some(mut field) = form.next_field().await.map_err(|_| bad_body())? {
            let is_file = field.file_name().is_some();
            if is_file {
                file_parts += 1;
            } else {
                field_parts += 1;
            }
            if file_parts > MAX_PARTS || field_parts > MAX_PARTS {
                return Err(bad_body());
            }
            match field.name() {
                Some("profile") => {
                    let bytes = read_capped(&mut field).await?;
                    profile = Some(String::from_utf8(bytes).map_err(|_| bad_body())?);
                }
                Some("archive") if !is_file => {
                    archive = read_capped(&mut field).await? == b"true";
                }
                Some("timezone") if !is_file => {
                    let bytes = read_capped(&mut field).await?;
                    timezone = Some(String::from_utf8(bytes).map_err(|_| bad_body())?);
                }
                Some("timezone_reread") if !is_file => {
                    let bytes = read_capped(&mut field).await?;
                    reread = matches!(bytes.as_slice(), b"true" | b"1");
                }
                Some("files") => {
                    let filename = field
                        .file_name()
                        .filter(|f| !f.is_empty())
                        .unwrap_or("upload")
                        .to_string();
                    let (path, out) = spool_dir
                        .create_async_file(&format!("part-{file_parts}-{}", ids::token_hex(8)))
                        .map_err(|e| Error::from(rt.blobs.name_full(Volume::Temporary, e)))?;
                    spool(&rt.blobs, &mut field, out).await?;
                    files.push(Spool { filename, path });
                }
                _ if !is_file => {
                    read_capped(&mut field).await?;
                }
                _ => {}
            }
        }
    }
    let mut e = Errors::new();
    if profile.is_none() {
        e.missing(vec![json!("body"), json!("profile")], Value::Null);
    }
    if files.is_empty() {
        e.missing(vec![json!("body"), json!("files")], Value::Null);
    }
    e.done()?;
    let profile = profile.unwrap_or_default();

    use ownhealth_core::review_locks::{MAX_REASSIGN_RETRIES, lock_upload_profiles};
    // A caller who may not import here (or, for the clinical archive, lacks its read scopes) hears that
    // first, whatever the files hold: the same checks as the filing transaction below, which makes them
    // again, in a short transaction of their own that ends before the files are read.
    let (household, owner_profile) = {
        let mut conn = rt.pool.acquire().await?;
        let mut check = sqlx::Connection::begin(&mut *conn).await?;
        let perm = caller.require(&mut check, &profile, None, Some("import")).await?;
        if archive {
            let permission =
                ownhealth_core::access::lock_own_permission(&mut check, principal, perm.profile.id).await?;
            if !ownhealth_core::archive::may_intake(&permission) {
                return Err(archive_scope());
            }
        }
        check.rollback().await?;
        (perm.profile.household_id, perm.profile.id)
    };
    // The format checks dispatch applies run on the spool first, so a refused file never publishes a blob.
    for file in &files {
        let (filename, path) = (file.filename.clone(), file.path.clone());
        let result = tokio::task::spawn_blocking(move || {
            ownhealth_core::documents::check_upload_spool(&filename, &path, archive)
        })
        .await
        .map_err(|error| Error::Other(error.into()))?;
        match result {
            Err(Error::Upload(message)) => {
                return Err(ApiError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_file", message).into());
            }
            other => other?,
        }
    }
    // Read the files before any lock, once for every attempt below, from the spooled bytes the attempts
    // land.
    let mut kinds = Vec::with_capacity(files.len());
    for f in &files {
        match ownhealth_core::documents::classify_spooled(&f.filename, &f.path, archive).await {
            Ok(kind) => kinds.push(kind),
            Err(Error::Upload(m)) => {
                return Err(Fail::Api(ApiError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "unsupported_file",
                    m,
                )));
            }
            Err(e) => return Err(e.into()),
        }
    }
    // A batch with a file no importer takes is refused before it stores anything or waits for any lock.
    if let Err(Error::Upload(m)) =
        ownhealth_core::documents::refuse_uploads(files.iter().map(|f| f.filename.as_str()), &kinds)
    {
        return Err(Fail::Api(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_file",
            m,
        )));
    }
    // Stage every file into the request's locked SpoolDir BEFORE acquiring any filing locks (and off
    // the async worker): copy, encryption, hashing and fsync all happen here with O(1) open file
    // descriptors. Inside the filing transaction, `land_staged_held` only checks the hold and
    // publishes each already-staged file under its write claim.
    let stage_all =
        |blobs: &ownhealth_core::blobs::BlobStore, dir: &ownhealth_core::blobs::SpoolDir, files: &[Spool]| {
            let (blobs, dir) = (blobs.clone(), dir.clone());
            let paths: Vec<std::path::PathBuf> = files.iter().map(|f| f.path.clone()).collect();
            let owner = ownhealth_core::blobs::BlobOwner::Profile(owner_profile);
            async move {
                tokio::task::spawn_blocking(move || -> Result<Vec<ownhealth_core::blobs::Staged>, Error> {
                    let mut out = Vec::with_capacity(paths.len());
                    for path in paths {
                        let f = std::fs::File::open(&path).map_err(ownhealth_core::blobs::BlobError::from)?;
                        out.push(blobs.stage_in(&dir, owner, f)?);
                    }
                    Ok(out)
                })
                .await
                .map_err(|e| Error::Other(e.into()))?
            }
        };
    let mut staged = stage_all(&rt.blobs, &spool_dir, &files).await?;
    let hashes: Vec<String> = staged.iter().map(|s| s.sha256().to_string()).collect();
    let hash_refs: Vec<&str> = hashes.iter().map(String::as_str).collect();
    async {
        let mut hold: Option<ownhealth_core::blobs::Hold> = None;
        let mut done = None;
        for _ in 0..MAX_REASSIGN_RETRIES {
            if staged.is_empty() {
                staged = stage_all(&rt.blobs, &spool_dir, &files).await?;
            }
            let held = match hold.take() {
                Some(h) => h,
                None => {
                    let mut c = rt.pool.acquire().await?;
                    ownhealth_core::blobs::hold_request_files(&mut c, household, owner_profile, &hash_refs).await?
                }
            };
            let mut tx = rt.pool.begin().await?;
            let perm = caller.require(&mut tx, &profile, None, Some("import")).await?;
            if perm.profile.id != owner_profile {
                return Err(profile_changed());
            }
            let archive_permission = if archive {
                let permission =
                    ownhealth_core::access::lock_own_permission(&mut tx, principal, perm.profile.id).await?;
                if !ownhealth_core::archive::may_intake(&permission) {
                    return Err(archive_scope());
                }
                Some(permission)
            } else {
                None
            };
            // never a refusal: a zone Postgres does not know, even by its current name, is no zone
            let zone = ownhealth_devices::cgm_csv::known_zone(&mut tx, timezone.as_deref()).await?;
            if let Some(permission) = &archive_permission {
                // The profile's archive turn: after its profile and grant locks (`lock_own_permission` above),
                // before any later lock of the order, as archive review takes it.
                ownhealth_core::archive::lock_profile(&mut tx, permission.profile.id).await?;
            }
            let (locked, claim) = lock_upload_profiles(&mut tx, perm.profile.id, &hash_refs).await?;
            // None: the hold's time came first; `staged` stays intact for the next try with a fresh hold
            let Some(landed) = ownhealth_core::blobs::land_staged_held(&mut tx, claim, &held, &mut staged).await?
            else {
                continue;
            };
            hold = Some(held);
            let stored: Vec<StoredFile> = files
                .iter()
                .zip(landed)
                .map(|(f, (sha256, size))| StoredFile {
                    filename: f.filename.clone(),
                    sha256,
                    size: i64::try_from(size).unwrap_or(i64::MAX),
                })
                .collect();
            let dispatched = match (&archive_permission, zone.as_deref()) {
                (Some(permission), _) => dispatch_archive_upload(&mut tx, permission, &stored, &kinds).await,
                // an explicit request to read a CGM export again in this zone
                (None, Some(z)) if reread => {
                    dispatch_classified_upload_rereading_zone(
                        &mut tx,
                        perm.profile.household_id,
                        perm.profile.id,
                        &stored,
                        &kinds,
                        z,
                    )
                    .await
                }
                _ => {
                    dispatch_classified_upload_in_zone(
                        &mut tx,
                        perm.profile.household_id,
                        perm.profile.id,
                        &stored,
                        &kinds,
                        zone.as_deref(),
                    )
                    .await
                }
            };
            let result = match dispatched {
                Ok(r) => r,
                Err(Error::Upload(m)) => {
                    return Err(Fail::Api(ApiError::new(
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "unsupported_file",
                        m,
                    )));
                }
                Err(e) => return Err(e.into()),
            };
            // a report uploaded again brings back the studies retracted with it that the caller may change
            let documents: Vec<Uuid> = result
                .get("items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|i| i.get("document_id").and_then(Value::as_str))
                .filter_map(|id| Uuid::parse_str(id).ok())
                .collect();
            let mut complete = true;
            for document_id in documents {
                if !crate::routes::documents::restore_studies(&mut tx, principal, document_id, &locked).await? {
                    complete = false;
                    break;
                }
            }
            if complete {
                done = Some((tx, perm.profile.id, result));
                break;
            }
            tx.rollback().await?;
        }
        drop(files);
        let (mut tx, profile_id, result) =
            done.ok_or_else(|| Error::Lifecycle("The upload's linked studies changed repeatedly.".into()))?;
        let shas: Vec<String> = result
            .get("items")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|i| i.get("sha256").and_then(Value::as_str).unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default();
        let mut audit = AuditEvent::new(principal.actor_kind(), "ui", "import");
        audit.actor_id = principal.user_id;
        audit.tool = Some("POST /api/imports".into());
        audit.profile_id = Some(profile_id);
        audit.resource_type = Some("upload".into());
        audit.resource_ids = Some(shas);
        write_audit(&mut tx, &audit).await?;
        tx.commit().await?;
        Ok::<_, Fail>(Json(result))
    }
    .await
}

/// A job's filename, error and result, left out of what the caller is shown.
fn withhold(j: &mut Value) {
    j["result"] = Value::Null;
    j["filename"] = Value::Null;
    j["last_error"] = Value::Null;
}

/// The summary of a genome import counts every fact of the file, the ones the minor rule keeps back too
/// (#561), and its error can name one. For a minor only the document stays in the summary, and the error says
/// nothing of a single fact ([`error_for_a_minor`]). The person is a minor when the job's profile or the
/// profile the file is on now is one.
///
/// The error quotes no digest to anyone ([`error_without_digest`]).
async fn withhold_genome_details(conn: &mut PgConnection, j: &mut Value) -> Result<(), Error> {
    if let Some(error) = j["last_error"].as_str().map(error_without_digest) {
        j["last_error"] = json!(error);
    }
    let own = j["profile_id"].as_str().and_then(|p| Uuid::parse_str(p).ok());
    let doc = j["result"]["document_id"]
        .as_str()
        .and_then(|d| Uuid::parse_str(d).ok());
    let now: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
    for id in own.into_iter().chain(now) {
        if let Some(profile) = get_profile(&mut *conn, id).await?
            && is_minor_now(&mut *conn, &profile).await?
        {
            if !j["result"].is_null() {
                j["result"] = json!({"document_id": j["result"]["document_id"]});
            }
            if let Some(error) = j["last_error"].as_str().map(error_for_a_minor) {
                j["last_error"] = json!(error);
            }
            break;
        }
    }
    Ok(())
}

/// The reasons an import counts for a row that matches, or may match, something stored before it.
const MATCH_REASONS: [&str; 8] = [
    "amended_value",
    "collection_time_unknown",
    "comparator_differs",
    "conflict",
    "copy_row_unmatched",
    "duplicate",
    "identical_in_earlier_edition",
    "range_or_interpretation_differs",
];

fn counted(result: &Value, reason: &str) -> i64 {
    result["reasons"][reason].as_i64().unwrap_or(0)
}

/// Whether the counts of an import tell of an earlier file.
fn tells_of_matches(result: &Value) -> bool {
    counted(result, "near_duplicate") > 0 || MATCH_REASONS.iter().any(|reason| counted(result, reason) > 0)
}

/// Takes the matches with an earlier file out of an import's counts, which then read as if that file had never
/// been there. With `near` the "probably the same" item goes. With `rows` the matches of single rows go: the linked
/// ones, stored as one more source of a result, count as accepted, and so do the `hidden` amendments, whose cards
/// no longer show.
fn leave_out_matches(result: &mut Value, near: bool, rows: bool, hidden: i64) {
    let near_items = counted(result, "near_duplicate");
    let linked = result["skipped"].as_i64().unwrap_or(0);
    let Some(fields) = result.as_object_mut() else {
        return;
    };
    let mut add = |key: &str, n: i64| {
        if let Some(count) = fields.get_mut(key)
            && let Some(now) = count.as_i64()
        {
            *count = json!((now + n).max(0));
        }
    };
    if near {
        add("queued", -near_items);
    }
    if rows {
        add("accepted", linked + hidden);
        add("skipped", -linked);
        add("queued", -hidden);
    }
    if let Some(reasons) = fields.get_mut("reasons").and_then(Value::as_object_mut) {
        reasons.retain(|reason, _| {
            !(near && reason == "near_duplicate" || rows && MATCH_REASONS.contains(&reason.as_str()))
        });
    }
}

/// The earlier files a finished PDF import matched.
#[derive(Default)]
struct Earlier {
    /// The file it is probably the same as.
    near: Option<Uuid>,
    /// The files of the results its rows met, or the report it replaces when they met none.
    files: BTreeSet<Uuid>,
    /// The files with the same pages, when a row met no result in the one it copies. The counts tell nothing beyond
    /// what any of them shows, so one that opens is enough.
    same_pages: BTreeSet<Uuid>,
    /// Whether it met something, and every match names its result or has a file with the same pages.
    traced: bool,
    /// Its amendments of a result whose file left the profile: the job that wrote them, the file, and how many. They
    /// show only to who opens it there.
    left: Vec<(Option<i64>, Uuid, i64)>,
    /// Its amendments that show to nobody, as the result is no longer on file and has lost its file: the job that
    /// wrote them, and how many.
    gone: Vec<(Option<i64>, i64)>,
}

/// The document, the job that wrote the amendments, whether they name no result that can be read, the file of the
/// result, a result without a file, and how many amendments.
type LeftRow = (Uuid, Option<i64>, bool, Option<Uuid>, Option<Uuid>, i64);

/// The jobs, of the finished PDF imports `asked` (the document, the job), that do not know which review items they wrote:
/// a run that names no job started while the import was open, and the import has no run of its own from then or later.
/// The run is from before the runs named their job, and another import of the document was open then too, or the
/// migration (1921) would have given it the run. Or a worker of the earlier version wrote it after the migration. A run
/// of its own that started before it does not help: an import that ran twice holds the counts of its last run.
async fn without_their_run(conn: &mut PgConnection, asked: &[(Uuid, i64)]) -> R<BTreeSet<i64>> {
    let (documents, jobs): (Vec<Uuid>, Vec<i64>) = asked.iter().copied().unzip();
    let unknown: Vec<i64> = sqlx::query_scalar(
        "select distinct j.id from unnest($1::uuid[], $2::bigint[]) as asked (document, id) \
             join job j on j.id = asked.id \
             join extraction_run r on r.document_id = asked.document and r.job_id is null and r.extractor <> 'agent' \
                 and r.started_at > j.created_at and r.started_at <= j.finished_at \
         where not exists (select 1 from extraction_run own where own.document_id = asked.document \
                           and own.job_id = j.id and own.started_at >= r.started_at)",
    )
    .bind(documents)
    .bind(jobs)
    .fetch_all(conn)
    .await?;
    Ok(unknown.into_iter().collect())
}

/// The [`Earlier`] files of the imports of `documents`.
async fn earlier_files(conn: &mut PgConnection, documents: &[Uuid]) -> R<HashMap<Uuid, Earlier>> {
    let mut out: HashMap<Uuid, Earlier> = HashMap::new();
    let named: Vec<(Uuid, Option<Uuid>, Option<Uuid>)> =
        sqlx::query_as("select id, near_duplicate_of, supersedes_document from document where id = any($1)")
            .bind(documents)
            .fetch_all(&mut *conn)
            .await?;
    let mut editions: Vec<(Uuid, Uuid)> = Vec::new();
    for (document, near, edition) in named {
        out.entry(document).or_default().near = near;
        editions.extend(edition.map(|edition| (document, edition)));
    }
    // the amendments of a result whose file left the profile, and those that name no result that can be read; one
    // that the date order moved to another day counts as before (`review::MOVED_FROM`). A document can be read more
    // than once, and each job counts the amendments it wrote: those of the run that names it. A job whose worker died
    // before it could finish runs again, and its result holds the counts of its last run only
    let left: Vec<LeftRow> = sqlx::query_as(
        "select i.document_id, r.job_id, old.id is null, d.id, case when d.id is null then o.id end, count(i.id) \
         from review_item i \
             cross join lateral (select coalesce(i.payload->>'old_observation_id', \
                                                 i.payload->>'moved_from_result') as id) named \
             cross join lateral (select case when pg_input_is_valid(named.id, 'uuid') \
                                             then named.id::uuid end as id) old \
             left join observation o on o.id = old.id left join src s on s.id = o.src_id \
             left join document d on d.id = coalesce(o.document_id, s.document_id) \
             left join candidate_row c on c.id = i.candidate_row_id \
             left join extraction_run r on r.id = c.extraction_run_id \
                 and not exists (select 1 from extraction_run later where later.document_id = r.document_id \
                                 and later.job_id = r.job_id and later.started_at > r.started_at) \
         where i.document_id = any($1) and (i.kind = 'amended_report' or i.payload->>'moved_from_result' is not null) \
           and (old.id is null or d.id is null or d.profile_id is distinct from i.profile_id) \
         group by i.document_id, r.job_id, old.id is null, d.id, case when d.id is null then o.id end",
    )
    .bind(documents)
    .fetch_all(&mut *conn)
    .await?;
    let (mut unnamed, mut copies) = (BTreeSet::new(), BTreeSet::new());
    // the results without a file that an import met, and how many amendments of each its job wrote
    let mut fileless: Vec<(Uuid, Option<i64>, Uuid, i64)> = Vec::new();
    for (document, job, unreadable, file, result, items) in left {
        if unreadable {
            unnamed.insert(document);
        }
        if let Some(file) = file {
            out.entry(document).or_default().left.push((job, file, items));
        }
        fileless.extend(result.map(|result| (document, job, result, items)));
    }
    // The results the checks name, reduced in the database: an import can hold hundreds of rows. The id ends the
    // detail, as `ownhealth_normalize::matched_result` reads it; the checks from before issue 551 name none,
    // and one without a detail counts as such.
    let checks: Vec<(Uuid, Vec<Uuid>, bool, bool)> = sqlx::query_as(
        "select document, coalesce(array_agg(id::uuid) filter (where named), '{}'), \
                bool_or(not named and copy), bool_or(not named and not copy) \
         from (select document, id, copy, coalesce(pg_input_is_valid(id, 'uuid'), false) as named \
               from (select distinct i.document_id as document, right(rtrim(told.detail, ')'), 36) as id, \
                            told.detail is not distinct from $2 as copy \
                     from review_item i, jsonb_to_recordset(jsonb_path_query_array(i.payload, \
                         '$.*[*] ? (@.ok == false && (@.name == \"duplicate\" || @.name == \"conflict\" \
                             || @.name == \"edition\"))')) told(detail text) \
                     where i.document_id = any($1) and i.kind in ('candidate_row', 'amended_report')) told) told \
         group by document",
    )
    .bind(documents)
    .bind(ownhealth_ingest_pdf::COPY_ROW_UNMATCHED)
    .fetch_all(&mut *conn)
    .await?;
    let (mut of, mut results) = (Vec::new(), Vec::new());
    for (document, named, copy, nameless) in checks {
        of.extend(std::iter::repeat_n(document, named.len()));
        results.extend(named);
        if copy {
            copies.insert(document);
        }
        if nameless {
            unnamed.insert(document);
        }
    }
    // The results the import met: those its rows cite, those its items amend and those its checks name. One without
    // a file of its own came from the one it replaced, and so did one of this very report that amends an earlier one.
    let met: Vec<(Uuid, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "with recursive met (document, id) as ( \
             select document_id, observation_id from observation_link where document_id = any($1) \
             union \
             select document_id, observation_id from review_item \
                 where document_id = any($1) and observation_id is not null \
             union \
             select document_id, case when pg_input_is_valid(payload->>'moved_from_result', 'uuid') \
                                      then (payload->>'moved_from_result')::uuid end from review_item \
                 where document_id = any($1) and payload->>'moved_from_result' is not null \
             union \
             select document, id from unnest($2::uuid[], $3::uuid[]) as named (document, id) \
             union \
             select met.document, o.supersedes from met join observation o on o.id = met.id \
                 left join src s on s.id = o.src_id \
                 where o.supersedes is not null \
                   and coalesce(o.document_id, s.document_id, met.document) = met.document \
         ) \
         select distinct met.document, coalesce(o.document_id, s.document_id), \
             case when coalesce(o.document_id, s.document_id) is null then o.id end \
             from met join observation o on o.id = met.id left join src s on s.id = o.src_id",
    )
    .bind(documents)
    .bind(&of)
    .bind(&results)
    .fetch_all(&mut *conn)
    .await?;
    for (document, file, result) in met {
        let earlier = out.entry(document).or_default();
        earlier.traced = true;
        // a row that repeats another one of this report tells of no earlier file
        earlier.files.extend(file.filter(|file| *file != document));
        fileless.extend(result.map(|result| (document, None, result, 0)));
    }
    // The matches name their results, so the report this one replaces decides only when they name none. A report that no
    // row met would otherwise change the counts on the day it is deleted (issue 658).
    for (document, edition) in editions {
        let earlier = out.entry(document).or_default();
        if !earlier.traced {
            earlier.traced = true;
            earlier.files.insert(edition);
        }
    }
    // nothing says whether the file of a result that is no longer on file had moved before it was deleted (issue 636)
    let results: Vec<Uuid> = fileless.iter().map(|(_, _, result, _)| *result).collect();
    let lost = ownhealth_normalize::results_without_their_file(&mut *conn, &results).await?;
    for (document, job, result, items) in fileless {
        if lost.contains(&result) {
            unnamed.insert(document);
            out.entry(document).or_default().gone.push((job, items));
        }
    }
    // a copy's row without a result in the original names none: the original is found by its pages
    let asked: Vec<Uuid> = copies.iter().copied().collect();
    for (document, original) in ownhealth_ingest_pdf::copied_files(&mut *conn, &asked).await? {
        copies.remove(&document);
        let earlier = out.entry(document).or_default();
        earlier.traced = true;
        earlier.same_pages.insert(original);
    }
    for document in unnamed.into_iter().chain(copies) {
        out.entry(document).or_default().traced = false;
    }
    Ok(out)
}

/// Import jobs of the caller's profiles, newest first; `ids=1,2,3` to poll specific ones. `profile`, a slug, leaves
/// only the jobs that were started on that profile, before the limit counts. A profile the caller cannot read has none,
/// as one that does not exist. The filter reads the job alone, never where its document is now: a job that shows
/// nothing of its document must not tell that by being in the list.
///
/// A job's filename names its upload, its error can quote it, and its result can count health data, so
/// each goes out only on the terms of what the job read ([`job_reader`], which a failed job's review
/// item follows too):
/// - a PDF job or a [`DOCUMENT_IMPORT_JOBS`](ownhealth_ingest_structured::DOCUMENT_IMPORT_JOBS) job, once its document exists: the scope that document
///   needs on the profile it is on now (a move does not rewrite a finished job), and read:sensitive
///   too for the result, as the document's import flags do (the summary's counts take in items the
///   review list hides). A job whose document is gone, or is on a profile the caller cannot read with
///   that scope, shows none of them; so does a PDF job that names no document. A structured job whose
///   document does not exist yet shows its filename and error with read:records on its profile.
/// - a genome import: as it is, but for a minor its result names the document only, and its error names no
///   single fact ([`withhold_genome_details`]).
/// - how many entries a structured job or a [`WEARABLE_JOBS`] job found in an earlier file: only to who may open every
///   file of the household. Anyone else gets the total alone ([`import_total`]).
/// - the matches a PDF job counts with an earlier file: only to who may open that one
///   ([`earlier_files`]). An import from before the runs named their job, that overlapped another one of the same
///   document, shows no result to anyone ([`without_their_run`]).
/// - a [`WEARABLE_JOBS`] job: read:wearables on its profile; a DICOM import: read:records.
///
/// A response that shows a job's filename, error or result writes one read audit row per profile it
/// read (for a document's job, the profile the document is on now) naming those jobs, for every job
/// kind. A job that shows only its state, kind and times is not a read of health data and is not
/// named, with one exception: a DICOM import is named for every caller with read:records on its
/// profile, whatever it shows. A response that names no job writes no row, except an empty one, which
/// writes a row with no profile (RUST-CONTRACTS.md section 3). A document's job that shows none of
/// its fields does not name its document either (`document_id` is null), as `GET /api/review` hides
/// the document of a failed job.
async fn jobs(State(rt): State<Runtime>, caller: Caller, Query(q): Query<Params>) -> R<Json<Value>> {
    let mut e = Errors::new();
    let limit = e.int("query", &q, "limit", 50, Some(1), Some(200));
    e.done()?;
    let ids: Option<Vec<i64>> = param(&q, "ids").filter(|s| !s.is_empty()).map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
            .filter_map(|i| i.parse().ok())
            .collect()
    });
    let mut tx = rt.pool.begin().await?;
    let perms = accessible_profiles(&mut tx, &caller.0).await?;
    let pids: Vec<String> = perms.iter().map(|p| p.profile.id.to_string()).collect();
    let profile = param(&q, "profile").filter(|slug| !slug.is_empty());
    let asked_of: Vec<String> = perms
        .iter()
        .filter(|p| profile.is_none_or(|slug| p.profile.slug == slug))
        .map(|p| p.profile.id.to_string())
        .collect();
    let rows = sqlx::query(
        "select id, kind, state, attempts, max_attempts, last_error, result, created_at, finished_at, \
         payload->>'profile_id' as profile_id, payload->>'filename' as filename, \
         payload->>'document_id' as document_id from job \
         where payload->>'profile_id' = any($1) and ($2::bigint[] is null or id = any($2)) \
         and ($2::bigint[] is not null or kind <> $4) \
         order by id desc limit $3",
    )
    .bind(&asked_of)
    .bind(&ids)
    .bind(limit)
    // a file's hold is no import: the list leaves it out, so it takes none of the newest imports' places
    .bind(ownhealth_core::blobs::HOLD_JOB)
    .fetch_all(&mut *tx)
    .await?;
    let mut jobs = rows
        .iter()
        .map(|r| row_to_json(r).map(Value::Object))
        .collect::<Result<Vec<_>, _>>()?;
    // A file can move to another profile, or close, after the job ended: what the counts tell of an earlier file is
    // settled each time they are read, here for the PDF imports.
    let imports: Vec<(Uuid, i64, bool)> = jobs
        .iter()
        .filter(|j| j["kind"] == "import.pdf" && !j["result"].is_null())
        .filter_map(|j| {
            let document = j["document_id"]
                .as_str()
                .or_else(|| j["result"]["document_id"].as_str())?;
            let matched = tells_of_matches(&j["result"]);
            Some((Uuid::parse_str(document).ok()?, j["id"].as_i64()?, matched))
        })
        .collect();
    let finished: Vec<(Uuid, i64)> = imports.iter().map(|(document, job, _)| (*document, *job)).collect();
    let unknown = if finished.is_empty() {
        BTreeSet::new()
    } else {
        without_their_run(&mut tx, &finished).await?
    };
    let matched: Vec<Uuid> = imports
        .iter()
        .filter(|(_, _, matched)| *matched)
        .map(|(document, ..)| *document)
        .collect();
    let earlier = if matched.is_empty() {
        HashMap::new()
    } else {
        earlier_files(&mut tx, &matched).await?
    };
    let asked: BTreeSet<Uuid> = earlier
        .values()
        .flat_map(|met| met.files.iter().chain(&met.same_pages).copied().chain(met.near))
        .collect();
    let asked = Vec::from_iter(asked);
    // a file that moved to another profile the caller reaches still opens to their own grant there
    let mut open_anywhere = BTreeSet::new();
    if !asked.is_empty() {
        for perm in &perms {
            open_anywhere.extend(ownhealth_core::documents::files_open(&mut tx, &perm.own_only(), &asked).await?);
        }
    }
    let mut open_here: HashMap<Uuid, BTreeSet<Uuid>> = HashMap::new();
    let breakdown = import_total::opens_every_file(&mut tx, &perms).await?;
    // Audit, by profile, every job whose filename, error or result goes out.
    let mut read_jobs = BTreeMap::<_, Vec<_>>::new();
    for j in &mut jobs {
        pydantic_datetimes(j, &["created_at", "finished_at"]);
        // a finished job keeps its result when the readings move to another profile (#633)
        ownhealth_core::documents::without_archive_digests(&mut j["result"]);
        let permission = j["profile_id"]
            .as_str()
            .and_then(|id| pids.iter().position(|pid| pid == id))
            .map(|i| &perms[i]);
        let kind = j["kind"].as_str().unwrap_or_default();
        let wearable = WEARABLE_JOBS.contains(&kind);
        let dicom = kind == ownhealth_imaging::import::JOB;
        let structured = ownhealth_ingest_structured::DOCUMENT_IMPORT_JOBS.contains(&kind);
        if let Some(perm) = permission {
            perm.record_read(if wearable { &["read:wearables"] } else { &[] });
        }
        let doc = j["document_id"]
            .as_str()
            .or_else(|| j["result"]["document_id"].as_str())
            .map(|d| Uuid::parse_str(d).ok());
        // the permission whose profile the shown fields belong to, when they may go out at all
        let mut reader = permission;
        match job_reader(kind, doc.is_some()) {
            JobReader::Profile => {}
            JobReader::Scope(scope) if wearable => {
                if !permission.is_some_and(|p| p.has(scope)) {
                    withhold(j);
                } else if !breakdown {
                    j["result"] = import_total::total_alone(j["kind"].as_str(), &j["result"]);
                }
            }
            JobReader::Scope(scope) if dicom => {
                if let Some(perm) = permission.filter(|p| p.has(scope)) {
                    perm.record_read(&[scope]);
                    read_jobs
                        .entry(Some(perm.profile.id))
                        .or_default()
                        .push(j["id"].to_string());
                } else {
                    withhold(j);
                }
            }
            // a document's job (PDF, C-CDA, FHIR, Apple Health)
            rule => {
                let shown = match (rule, doc) {
                    // a structured import before its document exists: the upload on the job's profile
                    (JobReader::Scope(scope), _) => permission.filter(|p| p.has(scope)).map(|p| (p, scope)),
                    (JobReader::Document, Some(Some(d))) => {
                        match ownhealth_core::documents::document_profile_scope(&mut tx, d).await? {
                            Some((Some(profile), scope)) => perms
                                .iter()
                                .find(|p| p.profile.id == profile && p.has(scope))
                                .map(|p| (p, scope)),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                reader = shown.map(|(p, _)| p);
                match shown {
                    Some((perm, scope)) => {
                        perm.record_read(&[scope]);
                        // an import that does not know its cards shows its counts to nobody, whatever they are:
                        // else the missing ones would tell of the hidden cards
                        let unknown = j["id"].as_i64().is_some_and(|id| unknown.contains(&id));
                        if unknown || !perm.may_read_sensitive(scope) {
                            j["result"] = Value::Null;
                        } else if structured {
                            if !breakdown {
                                j["result"] = import_total::total_alone(j["kind"].as_str(), &j["result"]);
                            }
                        } else if let Some(Some(d)) = doc
                            && tells_of_matches(&j["result"])
                        {
                            let nothing = Earlier::default();
                            let met = earlier.get(&d).unwrap_or(&nothing);
                            let open = match open_here.entry(perm.profile.id) {
                                Entry::Occupied(known) => known.into_mut(),
                                Entry::Vacant(new) => {
                                    let files = ownhealth_core::documents::files_open(&mut tx, perm, &asked).await?;
                                    new.insert(files)
                                }
                            };
                            // the "probably the same" item shows only while both files are on the profile
                            let near = met.near.is_none_or(|file| !open.contains(&file));
                            let opens = |file: &Uuid| open.contains(file) || open_anywhere.contains(file);
                            let rows = !met.traced
                                || !met.files.iter().all(opens)
                                || !(met.same_pages.is_empty() || met.same_pages.iter().any(opens));
                            let own = |job: Option<i64>| job.is_some() && job == j["id"].as_i64();
                            let left = met.left.iter().filter(|(job, file, _)| own(*job) && !opens(file));
                            let gone = met.gone.iter().filter(|(job, _)| own(*job));
                            let hidden: i64 = left.map(|(_, _, n)| n).chain(gone.map(|(_, n)| n)).sum();
                            leave_out_matches(&mut j["result"], near, rows, hidden);
                        }
                    }
                    None => {
                        withhold(j);
                        j["document_id"] = Value::Null;
                    }
                }
            }
        }
        if j["kind"] == GENOME_JOB && !(j["result"].is_null() && j["last_error"].is_null()) {
            withhold_genome_details(&mut tx, j).await?;
        }
        // A filename names a document, an error can quote it, and a result can expose health data. A
        // job that shows none of them (an unfinished poll, a withheld job) is no read.
        let shown = ["filename", "last_error", "result"]
            .iter()
            .any(|field| !j[*field].is_null());
        if !dicom
            && shown
            && let Some(perm) = reader
        {
            read_jobs
                .entry(Some(perm.profile.id))
                .or_default()
                .push(j["id"].to_string());
        }
    }
    if jobs.is_empty() {
        read_jobs.insert(None, Vec::new());
    }
    for (profile_id, job_ids) in read_jobs {
        let mut audit = AuditEvent::new(caller.0.actor_kind(), "ui", "read");
        audit.actor_id = caller.0.user_id;
        audit.token_id = caller.0.token_id;
        audit.tool = Some("GET /api/jobs".into());
        audit.profile_id = profile_id;
        audit.resource_type = Some("job".into());
        audit.rows_out = i32::try_from(job_ids.len()).ok();
        audit.resource_ids = Some(job_ids);
        write_audit(&mut tx, &audit).await?;
    }
    tx.commit().await?;
    Ok(Json(json!({"jobs": jobs})))
}
