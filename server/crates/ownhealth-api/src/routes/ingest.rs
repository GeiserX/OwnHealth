//! Lane B (v0.2): the push inboxes over REST (`ownhealth_inbox::{paperless, share}`).
//!
//! | Route | Auth | What |
//! |---|---|---|
//! | `POST /ingest/paperless` | `X-OwnHealth-Secret: oh_ing_...` of a `paperless` source | `{"doc_url": ...}` -> `{"outcome": ...}` |
//! | `POST /ingest/share` | session (the PWA share target, Android) | multipart `files`, `profile` (default `me`) -> `{"items": [...]}` |
//! | `POST /ingest/shortcut` | `Authorization: Bearer oh_ing_...` of a `shortcut` source | multipart `file` or `files` (the iOS Shortcut) -> `{"items": [...]}` |
//!
//! ingestion.md 3 names `/api/ingest/upload` for the Shortcut; that route takes sessions only, so the
//! token-bound upload has its own path (RUST-CONTRACTS.md section 10). A push token works only on the
//! route of its source's kind (403 `wrong_source` elsewhere). The share target is opened by the phone
//! as a page: a request with `Sec-Fetch-Mode: navigate` is answered with a redirect to the review queue
//! instead of JSON.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use ownhealth_core::arrive::Arrived;
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::documents::StoredFile;
use ownhealth_core::sources::{RunOutcome, RunProblem, Source, begin_run, finish_run};
use ownhealth_core::{Error, Runtime, ids};
use ownhealth_inbox::{paperless, share};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::error::ApiError;
use crate::routes::auth::{Fail, R};
use crate::{Caller, SourceCaller};

/// A phone push holds at most this much (photos and lab PDFs, not Apple Health exports).
const MAX_BODY: usize = 100 * 1024 * 1024;
/// At most this many files per push, and 1 MiB per text field.
const MAX_FILES: usize = 20;
const MAX_FIELD: usize = 1024 * 1024;

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/ingest/paperless", post(paperless_webhook))
        .route(
            "/ingest/share",
            post(share_target).layer(DefaultBodyLimit::max(MAX_BODY)),
        )
        .route(
            "/ingest/shortcut",
            post(shortcut).layer(DefaultBodyLimit::max(MAX_BODY)),
        )
}

fn wrong_source(kind: &str) -> Fail {
    Fail::Api(ApiError::new(
        StatusCode::FORBIDDEN,
        "wrong_source",
        format!("This token belongs to a {kind} source, not to this inbox."),
    ))
}

fn bad_body(message: &str) -> Fail {
    Fail::Api(ApiError::new(StatusCode::BAD_REQUEST, "bad_request", message))
}

// ------------------------------------------------------------ Paperless ----

async fn paperless_webhook(
    State(rt): State<Runtime>,
    SourceCaller(source): SourceCaller,
    body: Bytes,
) -> R<Json<Value>> {
    if source.kind != paperless::CHANNEL {
        return Err(wrong_source(&source.kind));
    }
    let body: Value = serde_json::from_slice(&body).map_err(|_| bad_body("The body is not JSON."))?;
    let arrived = paperless::handle_webhook(&rt, &source, &body).await?;
    Ok(Json(serde_json::to_value(arrived).map_err(Error::from)?))
}

// ------------------------------------------------------- phone uploads ----

/// A pushed file inside the request's locked [`ownhealth_core::blobs::SpoolDir`]: its own file
/// descriptor is closed right after writing, while the directory lock keeps the spool sweep away.
struct Spool {
    filename: String,
    path: std::path::PathBuf,
}

struct Form {
    dir: ownhealth_core::blobs::SpoolDir,
    profile: Option<String>,
    files: Vec<Spool>,
}

async fn read_form(rt: &Runtime, req: Request, file_fields: &[&str]) -> R<Form> {
    let mut form = Multipart::from_request(req, rt)
        .await
        .map_err(|_| bad_body("Send the files as multipart/form-data."))?;
    let dir = rt.blobs.spool_dir().map_err(Error::from)?;
    let mut out = Form {
        dir,
        profile: None,
        files: Vec::new(),
    };
    while let Some(mut field) = form.next_field().await.map_err(|_| bad_body("The form is broken."))? {
        let name = field.name().unwrap_or_default().to_string();
        if file_fields.contains(&name.as_str()) && field.file_name().is_some() {
            if out.files.len() >= MAX_FILES {
                return Err(bad_body("Too many files in one push."));
            }
            let filename = field
                .file_name()
                .filter(|f| !f.is_empty())
                .unwrap_or("shared")
                .to_string();
            let (path, mut f) = out
                .dir
                .create_async_file(&format!("push-{}-{}", out.files.len(), ids::token_hex(8)))
                .map_err(Error::from)?;
            out.files.push(Spool { filename, path });
            while let Some(chunk) = field.chunk().await.map_err(|_| bad_body("The form is broken."))? {
                f.write_all(&chunk).await.map_err(Error::from)?;
            }
            f.flush().await.map_err(Error::from)?;
        } else {
            let mut buf = Vec::new();
            while let Some(c) = field.chunk().await.map_err(|_| bad_body("The form is broken."))? {
                if buf.len() + c.len() > MAX_FIELD {
                    return Err(bad_body("A form field is too large."));
                }
                buf.extend_from_slice(&c);
            }
            if name == "profile" {
                out.profile = Some(String::from_utf8(buf).map_err(|_| bad_body("The profile is not text."))?);
            }
        }
    }
    if out.files.is_empty() {
        return Err(Fail::Api(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "no_files",
            "The push holds no file.",
        )));
    }
    Ok(out)
}

/// What the spooled files land as, staged off the async threads before any connection or lock is
/// held: each file's staged copy, its sha256, and the export keys of the account exports among them
/// (`arrive::export_of`).
struct Spooled {
    staged: Vec<ownhealth_core::blobs::Staged>,
    shas: Vec<String>,
    exports: std::collections::BTreeSet<&'static str>,
}

async fn read_spools(rt: &Runtime, profile: Uuid, form: &Form) -> R<Spooled> {
    let owner = BlobOwner::Profile(profile);
    let mut read = Spooled {
        staged: Vec::with_capacity(form.files.len()),
        shas: Vec::with_capacity(form.files.len()),
        exports: std::collections::BTreeSet::new(),
    };
    for f in &form.files {
        let (blobs, dir, path, name) = (rt.blobs.clone(), form.dir.clone(), f.path.clone(), f.filename.clone());
        let (staged, export) = tokio::task::spawn_blocking(move || -> ownhealth_core::error::Result<_> {
            let export = ownhealth_core::arrive::export_of(&name, std::fs::File::open(&path)?)?;
            let staged = blobs.stage_in(&dir, owner, std::fs::File::open(&path)?)?;
            Ok((staged, export))
        })
        .await
        .map_err(|e| Error::Other(e.into()))??;
        read.shas.push(staged.sha256().to_string());
        read.staged.push(staged);
        read.exports.extend(export);
    }
    Ok(read)
}

/// How many times a push holds its files again when their hold's time came before they landed.
const HOLD_TRIES: usize = 3;

/// Hold the spooled files of `profile` ([`read_spools`]), committed on a connection of its own before the
/// filing transaction opens, so a push holds one connection at a time.
async fn hold(rt: &Runtime, household: Uuid, profile: Uuid, read: &Spooled) -> R<ownhealth_core::blobs::Hold> {
    let shas: Vec<&str> = read.shas.iter().map(String::as_str).collect();
    let mut c = rt.pool.acquire().await?;
    Ok(ownhealth_core::blobs::hold_request_files(&mut c, household, profile, &shas).await?)
}

/// Publish the already-staged files in the blob store under the write claims of `conn`'s
/// transaction, which the arrivals of the same transaction hold until they commit. The export keys
/// of the account exports among them come first (`arrive::lock_arrival`): the lock order puts them
/// before file claims. `hold`, committed before the transaction opened ([`hold`]), keeps the files
/// until the transaction commits and ends it (`blobs::land_staged_held`); when it does not commit,
/// the hold removes them at its time. None, with nothing landed and `read.staged` intact, when the
/// hold's time came first: roll back and hold them again.
async fn store(
    conn: &mut sqlx::PgConnection,
    hold: &ownhealth_core::blobs::Hold,
    profile: Uuid,
    files: &[Spool],
    read: &mut Spooled,
    shortcut: Option<&Source>,
) -> R<Option<Vec<StoredFile>>> {
    let owner = BlobOwner::Profile(profile);
    ownhealth_core::arrive::lock_arrival(&mut *conn, profile, read.exports.iter().copied()).await?;
    let pairs: Vec<(BlobOwner, &str)> = read.shas.iter().map(|sha| (owner, sha.as_str())).collect();
    let claim =
        ownhealth_core::blobs::claim_writes(&mut *conn, &pairs, ownhealth_core::blobs::ClaimMode::Write).await?;
    // The export and file locks precede the source. Recheck the authenticated snapshot
    // under the source lock before publishing any bytes, and hold it through filing.
    if let Some(source) = shortcut {
        use ownhealth_core::lock_set::{RowMode, lock_source};
        lock_source(conn, source.id, RowMode::Update).await?;
        ownhealth_core::sources::check_personal_feed(conn, source).await?;
    }
    let Some(landed) = ownhealth_core::blobs::land_staged_held(conn, claim, hold, &mut read.staged).await? else {
        return Ok(None);
    };
    Ok(Some(
        files
            .iter()
            .zip(landed)
            .map(|(f, (sha256, size))| StoredFile {
                filename: f.filename.clone(),
                sha256,
                size: i64::try_from(size).unwrap_or(i64::MAX),
            })
            .collect(),
    ))
}

/// The push's files outlived [`HOLD_TRIES`] holds before they could land.
fn hold_lapsed() -> Fail {
    Error::Lifecycle("The push waited too long to file its files. Send it again.".into()).into()
}

fn items(stored: &[StoredFile], arrived: &[Arrived]) -> R<Value> {
    let mut out = Vec::with_capacity(stored.len());
    for (f, a) in stored.iter().zip(arrived) {
        let mut v = serde_json::to_value(a).map_err(Error::from)?;
        if let Value::Object(m) = &mut v {
            m.insert("filename".into(), json!(f.filename));
            m.insert("sha256".into(), json!(f.sha256));
        }
        out.push(v);
    }
    Ok(json!({"items": out}))
}

async fn share_target(State(rt): State<Runtime>, caller: Caller, headers: HeaderMap, req: Request) -> R<Response> {
    let form = read_form(&rt, req, &["files", "file"]).await?;
    let profile = form
        .profile
        .clone()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| "me".into());
    // the profile is resolved, and the files held, before the filing transaction opens ([`hold`])
    let (household, profile_id) = {
        let mut c = rt.pool.acquire().await?;
        let perm = caller.require(&mut c, profile.trim(), None, Some("import")).await?;
        (perm.profile.household_id, perm.profile.id)
    };
    // the files land before the transaction that names them commits: when it does not, their hold
    // removes them (`store`)
    let filed = async {
        let mut read = read_spools(&rt, profile_id, &form).await?;
        for _ in 0..HOLD_TRIES {
            let held = hold(&rt, household, profile_id, &read).await?;
            let mut tx = rt.pool.begin().await?;
            let perm = caller.require(&mut tx, profile.trim(), None, Some("import")).await?;
            if perm.profile.id != profile_id {
                return Err(Fail::Api(ApiError::new(
                    StatusCode::CONFLICT,
                    "profile_changed",
                    "The profile changed during the upload. Share the files again.",
                )));
            }
            let Some(stored) = store(&mut tx, &held, profile_id, &form.files, &mut read, None).await? else {
                continue;
            };
            let arrived = share::ingest_files(
                &mut tx,
                &rt.blobs,
                perm.profile.household_id,
                perm.profile.id,
                None,
                "share",
                &stored,
            )
            .await?;
            let mut audit = AuditEvent::new(caller.0.actor_kind(), "ui", "import");
            audit.actor_id = caller.0.user_id;
            audit.tool = Some("POST /api/ingest/share".into());
            audit.profile_id = Some(perm.profile.id);
            audit.resource_type = Some("upload".into());
            audit.resource_ids = Some(stored.iter().map(|s| s.sha256.clone()).collect());
            write_audit(&mut tx, &audit).await?;
            tx.commit().await?;
            return Ok::<_, Fail>((stored, arrived));
        }
        Err(hold_lapsed())
    }
    .await;
    drop(form);
    let (stored, arrived) = filed?;
    if headers.get("sec-fetch-mode").and_then(|v| v.to_str().ok()) == Some("navigate") {
        return Ok((StatusCode::SEE_OTHER, [(header::LOCATION, "/import-review")]).into_response());
    }
    Ok(Json(items(&stored, &arrived)?).into_response())
}

async fn shortcut_push(rt: &Runtime, source: &Source, req: Request) -> R<(RunOutcome, Value)> {
    let profile_id = source.profile_id.ok_or_else(|| {
        Fail::Api(ApiError::new(
            StatusCode::CONFLICT,
            "no_profile",
            "This Shortcut source is not bound to a profile.",
        ))
    })?;
    let form = read_form(rt, req, &["file", "files"]).await?;
    // the files land before the transaction that names them commits: when it does not, their hold
    // removes them (`store`); the hold commits before that transaction opens ([`hold`])
    let filed = async {
        let mut read = match read_spools(rt, profile_id, &form).await {
            Ok(read) => read,
            Err(Fail::Api(ref e)) if e.code == "profile_deleted" => {
                return Err(Error::Lifecycle(ownhealth_core::sources::STALE_DELIVERY.into()).into());
            }
            Err(err) => return Err(err),
        };
        for _ in 0..HOLD_TRIES {
            let held = hold(rt, source.household_id, profile_id, &read).await?;
            let mut tx = rt.pool.begin().await?;
            // Preserve the stale-delivery response if the profile disappeared during upload.
            if !ownhealth_core::lock_set::lock_profile(&mut tx, profile_id, ownhealth_core::lock_set::RowMode::Share)
                .await?
            {
                return Err(Error::Lifecycle(ownhealth_core::sources::STALE_DELIVERY.into()).into());
            }
            let Some(stored) = store(&mut tx, &held, profile_id, &form.files, &mut read, Some(source)).await? else {
                continue;
            };
            let arrived = share::ingest_files(
                &mut tx,
                &rt.blobs,
                source.household_id,
                profile_id,
                Some(source.id),
                "shortcut",
                &stored,
            )
            .await?;
            tx.commit().await?;
            return Ok::<_, Fail>((stored, arrived));
        }
        Err(hold_lapsed())
    }
    .await;
    drop(form);
    let (stored, arrived) = filed?;
    let mut o = RunOutcome::default();
    for a in &arrived {
        o.seen += 1;
        match a {
            Arrived::Queued { .. } => o.new += 1,
            Arrived::Duplicate { .. } | Arrived::AlreadySeen { .. } => o.duplicate += 1,
            Arrived::Unsupported { .. } => o.problems.push(RunProblem {
                code: "unsupported".into(),
                message: "the Shortcut sent a file type OwnHealth does not import".into(),
            }),
        }
    }
    Ok((o, items(&stored, &arrived)?))
}

async fn shortcut(State(rt): State<Runtime>, SourceCaller(source): SourceCaller, req: Request) -> R<Json<Value>> {
    if source.kind != "shortcut" {
        return Err(wrong_source(&source.kind));
    }
    let run_id = {
        let mut conn = rt.pool.acquire().await?;
        match begin_run(&mut conn, source.id, "push", None).await {
            Ok(run_id) => run_id,
            Err(Error::Db(sqlx::Error::Database(db))) if db.code().as_deref() == Some("23503") => {
                return Err(Error::Lifecycle(ownhealth_core::sources::STALE_DELIVERY.into()).into());
            }
            Err(err) => return Err(err.into()),
        }
    };
    let result = shortcut_push(&rt, &source, req).await;
    let mut conn = rt.pool.acquire().await?;
    let finished = match &result {
        Ok((o, _)) => finish_run(&mut conn, run_id, Ok(o)).await,
        Err(Fail::Api(e)) => finish_run(&mut conn, run_id, Err(&e.message)).await,
        Err(Fail::Invalid(_)) => finish_run(&mut conn, run_id, Err("invalid request")).await,
    };
    match finished {
        // A deleted inbox takes its run with it by cascade. The push keeps its stale-delivery
        // conflict, and the missing run is no new fault to expose as a 500.
        Err(Error::Db(sqlx::Error::RowNotFound)) => {}
        finished => finished?,
    }
    result.map(|(_, v)| Json(v))
}
