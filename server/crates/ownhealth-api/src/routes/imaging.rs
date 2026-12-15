//! v1.0 imaging: DICOM studies from hospital CDs and zips (slice 41).
//!
//! ```text
//! POST   /api/imaging/import         multipart: profile, files (one zip, or the files of a CD folder)
//! DELETE /api/imaging/imports/{id}   remove an upload none of whose studies is on the record
//! ```
//!
//! One part that is a zip is kept as it is. Anything else is a folder: its parts (at most
//! [`MAX_FOLDER_FILES`], each named by its path inside the folder) are written into one zip. The zip
//! is stored for the profile before anything reads it and recorded as an `imaging_import`; the
//! `import.dicom` job (ownhealth-imaging) then sends its studies to Orthanc and records each one. The
//! answer is `{import_id, duplicate, job_id, files}`; `GET /api/jobs?ids=` follows the job. The same
//! zip again is the same import, and its job sends nothing new. Send `profile` once, before any
//! files. The app checks the `import` action on that profile before spooling any files. Imaging
//! must be on (503 `imaging_off`). A zip of more entries than the import reads
//! ([`MAX_ENTRIES`]) answers 413 `too_many_files` before anything is kept.
//!
//! An upload that went to the wrong profile holds studies that wait in review. `DELETE` removes it
//! with its held studies and, by job, its zip (`ownhealth_imaging::remove`). It needs the `import`
//! action and `read:records` on the caller's own grant, and refuses with 409 `upload_recorded` while a
//! study of the upload is on the record, 409 `upload_importing` while its import is queued or running,
//! and 409 `upload_changed` when a new held study of it appeared while the removal waited. Closing the
//! last held study of such an upload in review removes it too.

use std::path::PathBuf;

use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Request, State};
use axum::http::StatusCode;
use axum::routing::{delete, post};
use axum::{Json, Router};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::features::Feature;
use ownhealth_core::{Error, Runtime};
use ownhealth_imaging::import::MAX_ENTRIES;
use ownhealth_imaging::remove::{self, Removal};
use ownhealth_imaging::upload::{self, MAX_FOLDER_FILES, ZipRefused, zip_files, zip_folder};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::Caller;
use crate::error::ApiError;
use crate::routes::auth::{Fail, R};
use crate::validate::Errors;

/// The audit action of an upload.
pub const AUDIT_ACTION: &str = "imaging.import";
/// The audit action of an upload's removal.
pub const REMOVE_ACTION: &str = "imaging.remove_upload";
/// A form holds at most this many parts that are not files, each of at most 1 MiB.
const MAX_FIELDS: usize = 1000;
const MAX_FIELD: usize = 1024 * 1024;

pub fn router() -> Router<Runtime> {
    // a CD runs to hundreds of megabytes: no body cap, as /api/imports
    Router::new()
        .route("/imaging/import", post(import).layer(DefaultBodyLimit::disable()))
        .route("/imaging/imports/{import_id}", delete(remove_upload))
}

fn no_upload() -> Fail {
    Fail::Api(ApiError::new(StatusCode::NOT_FOUND, "not_found", "No such upload."))
}

/// `DELETE /api/imaging/imports/{id}`: an upload none of whose studies is on the record, with its held
/// studies; its zip goes by job.
async fn remove_upload(State(rt): State<Runtime>, caller: Caller, Path(import_id): Path<String>) -> R<Json<Value>> {
    let principal = &caller.0;
    let import_id = uuid::Uuid::parse_str(&import_id).map_err(|_| no_upload())?;
    let mut tx = rt.pool.begin().await?;
    let profile: Option<uuid::Uuid> = sqlx::query_scalar("select profile_id from imaging_import where id = $1")
        .bind(import_id)
        .fetch_optional(&mut *tx)
        .await?;
    let profile = profile.ok_or_else(no_upload)?;
    let perm = match caller
        .require(&mut tx, &profile.to_string(), Some("read:records"), Some("import"))
        .await
    {
        Ok(p) => p,
        Err(e) if e.status == StatusCode::NOT_FOUND => return Err(no_upload()),
        Err(e) => return Err(e.into()),
    };
    // emergency access only reads: removing held studies needs read:records on the caller's own grant
    if !perm.own_only().has("read:records") {
        return Err(Error::access_denied(
            "break_glass",
            "Emergency access only reads; removing an upload needs your own grant.",
        )
        .into());
    }
    let dismissed = match remove::remove(&mut tx, import_id, principal.user_id, true).await? {
        Removal::Removed { dismissed } => dismissed,
        Removal::Gone => return Err(no_upload()),
        Removal::Recorded => {
            return Err(Fail::Api(ApiError::new(
                StatusCode::CONFLICT,
                "upload_recorded",
                "A study from this upload is on the record, so the upload stays.",
            )));
        }
        Removal::Importing => {
            return Err(Fail::Api(ApiError::new(
                StatusCode::CONFLICT,
                "upload_importing",
                "This upload is still being imported. Try again when the import ends.",
            )));
        }
        Removal::Waiting => {
            return Err(Fail::Api(ApiError::new(
                StatusCode::CONFLICT,
                "upload_changed",
                "This upload has a new held study since you asked. Look at its held studies, then try again.",
            )));
        }
    };
    let mut audit = AuditEvent::new(principal.actor_kind(), "ui", REMOVE_ACTION);
    audit.actor_id = principal.user_id;
    audit.token_id = principal.token_id;
    audit.tool = Some("DELETE /api/imaging/imports".into());
    audit.profile_id = Some(perm.profile.id);
    audit.resource_type = Some("imaging_import".into());
    audit.resource_ids = Some(vec![import_id.to_string()]);
    write_audit(&mut tx, &audit).await?;
    tx.commit().await?;
    Ok(Json(
        json!({"import_id": import_id, "removed": true, "dismissed": dismissed}),
    ))
}

/// A spooled part, removed from disk when dropped.
struct Spool {
    name: String,
    path: PathBuf,
    zip_intent: bool,
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn bad_body() -> Fail {
    Fail::Api(ApiError::new(
        StatusCode::BAD_REQUEST,
        "bad_request",
        "There was an error parsing the body",
    ))
}

fn too_many_files() -> Fail {
    Fail::Api(ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_many_files",
        format!("A folder upload holds at most {MAX_FOLDER_FILES} files. Zip the disc and upload the zip."),
    ))
}

async fn read_field(field: &mut axum::extract::multipart::Field<'_>) -> R<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(c) = field.chunk().await.map_err(|_| bad_body())? {
        if buf.len() + c.len() > MAX_FIELD {
            return Err(bad_body());
        }
        buf.extend_from_slice(&c);
    }
    Ok(buf)
}

async fn spool(field: &mut axum::extract::multipart::Field<'_>, mut out: tokio::fs::File) -> R<()> {
    // plaintext until the store takes it: readable by this user only (SpoolDir)
    while let Some(chunk) = field.chunk().await.map_err(|_| bad_body())? {
        out.write_all(&chunk).await.map_err(Error::from)?;
    }
    out.flush().await.map_err(Error::from)?;
    Ok(())
}

async fn import(State(rt): State<Runtime>, caller: Caller, req: Request) -> R<Json<Value>> {
    if !Feature::Imaging.on(&rt.settings) {
        return Err(Fail::Api(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "imaging_off",
            "Imaging is off: it needs the imaging compose profile and OWNHEALTH_ORTHANC_URL.",
        )));
    }
    let principal = &caller.0;
    let mut spool_dir: Option<ownhealth_core::blobs::SpoolDir> = None;
    let mut profile = None;
    let mut files: Vec<Spool> = Vec::new();
    if let Ok(mut form) = Multipart::from_request(req, &rt).await {
        let mut fields = 0usize;
        while let Some(mut field) = form.next_field().await.map_err(|_| bad_body())? {
            let is_file = field.file_name().is_some();
            let field_name = field.name().map(str::to_string);
            match field_name.as_deref() {
                Some("files") if is_file => {
                    if profile.is_none() {
                        return Err(Fail::Api(ApiError::new(
                            StatusCode::BAD_REQUEST,
                            "bad_request",
                            "Send the profile field before the files.",
                        )));
                    }
                    if files.len() >= MAX_FOLDER_FILES {
                        return Err(too_many_files());
                    }
                    let name = field.file_name().unwrap_or_default().to_string();
                    let zip_intent = name
                        .rsplit_once('.')
                        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("zip"))
                        || field.content_type().is_some_and(|mime| {
                            matches!(
                                mime.split(';').next().unwrap_or_default().trim(),
                                "application/zip" | "application/x-zip" | "application/x-zip-compressed"
                            )
                        });
                    let dir = match &spool_dir {
                        Some(d) => d,
                        None => spool_dir.insert(rt.blobs.spool_dir().map_err(Error::from)?),
                    };
                    let (path, out) = dir
                        .create_async_file(&upload::spool_name(false))
                        .map_err(Error::from)?;
                    // the SpoolDir keeps every part sweep-protected and removes them on drop
                    files.push(Spool {
                        name,
                        path,
                        zip_intent,
                    });
                    spool(&mut field, out).await?;
                }
                _ if is_file => return Err(bad_body()),
                name => {
                    fields += 1;
                    if fields > MAX_FIELDS {
                        return Err(bad_body());
                    }
                    let is_profile = name == Some("profile");
                    if is_profile && profile.is_some() {
                        return Err(bad_body());
                    }
                    let bytes = read_field(&mut field).await?;
                    if is_profile {
                        let slug = String::from_utf8(bytes).map_err(|_| bad_body())?;
                        // Release the connection before reading or zipping any files.
                        let mut conn = rt.pool.acquire().await?;
                        let perm = caller.require(&mut conn, &slug, None, Some("import")).await?;
                        profile = Some((slug, perm.profile.id));
                    }
                }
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
    let (profile, profile_id) = profile.ok_or_else(bad_body)?;
    let spool_dir = spool_dir.ok_or_else(bad_body)?;

    let one_zip = match files.as_slice() {
        [only] if only.zip_intent => true,
        [only] => {
            let mut head = [0u8; 4];
            let result = tokio::fs::File::open(&only.path)
                .await
                .map_err(Error::from)?
                .read_exact(&mut head)
                .await;
            match result {
                Ok(_) => matches!(&head, b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08" | b"PK\x06\x06"),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => false,
                Err(e) => return Err(Error::from(e).into()),
            }
        }
        _ => false,
    };
    // One zip is kept as it came; a folder becomes one zip of its files, both inside `spool_dir`
    // so they remain sweep-protected from creation through final publication.
    let folder_path = (!one_zip)
        .then(|| spool_dir.file_path(&upload::spool_name(true)))
        .transpose()
        .map_err(Error::from)?;
    let filename = if one_zip {
        files[0].name.rsplit(['/', '\\']).next().unwrap_or_default().to_string()
    } else {
        folder_name(&files[0].name, files.len())
    };
    let owner = BlobOwner::Profile(profile_id);
    let (blobs, dir) = (rt.blobs.clone(), spool_dir.clone());
    let (count, staged_one) = tokio::task::spawn_blocking(move || -> Result<_, Fail> {
        // The blocking task owns every input and the generated ZIP, even if the request ends, and
        // stages the ZIP into `spool_dir` before any filing locks are acquired.
        let (count, zip) = if let Some(path) = folder_path {
            let parts: Vec<_> = files.iter().map(|f| (f.name.clone(), f.path.clone())).collect();
            zip_folder(&parts, &path).map_err(Error::from)?;
            (parts.len(), Spool { name: String::new(), path, zip_intent: false })
        } else {
            let zip = files.into_iter().next().ok_or_else(bad_body)?;
            let count = zip_files(&zip.path).map_err(|refused| match refused {
                ZipRefused::Invalid(why) => Fail::Api(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_zip",
                    format!("This zip does not open: {why}"),
                )),
                ZipRefused::TooMany(n) => Fail::Api(ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "too_many_files",
                    format!("This zip holds {n} files; an import reads at most {MAX_ENTRIES}. Split the disc into smaller zips."),
                )),
            })?;
            (count, zip)
        };
        let file = std::fs::File::open(&zip.path)
            .map_err(ownhealth_core::blobs::BlobError::from)
            .map_err(Error::from)?;
        let staged = blobs.stage_in(&dir, owner, file).map_err(Error::from)?;
        Ok((count, staged))
    })
    .await
    .map_err(|e| Error::Other(e.into()))??;
    let sha = staged_one.sha256().to_string();
    let mut staged = vec![staged_one];
    // The zip's hold commits on a connection of its own before the transaction that records the upload
    // opens, so the upload holds one connection at a time. That transaction makes the same check again,
    // publishes the already-staged zip under the upload's claim, held exclusively until the row that
    // names it commits, as the upload's own lock takes it (`review_locks::add_imaging_import`), and
    // ends the hold (`blobs::land_staged_held`): an upload that does not commit leaves the hold, which
    // removes the zip at its time. A hold whose time came before the zip landed is taken again without
    // re-staging.
    let mut filing = None;
    for _ in 0..HOLD_TRIES {
        let hold = {
            let mut c = rt.pool.acquire().await?;
            let perm = caller.require(&mut c, &profile, None, Some("import")).await?;
            if perm.profile.id != profile_id {
                return Err(profile_changed());
            }
            ownhealth_core::blobs::hold_request_files(&mut c, perm.profile.household_id, profile_id, &[sha.as_str()])
                .await?
        };
        let mut tx = rt.pool.begin().await?;
        let perm = caller.require(&mut tx, &profile, None, Some("import")).await?;
        if perm.profile.id != profile_id {
            return Err(profile_changed());
        }
        let claim = ownhealth_core::blobs::claim_writes(
            &mut tx,
            &[(owner, sha.as_str())],
            ownhealth_core::blobs::ClaimMode::WriteAlone,
        )
        .await?;
        if let Some(mut landed) =
            ownhealth_core::blobs::land_staged_held(&mut tx, claim, &hold, &mut staged).await?
        {
            filing = Some((tx, perm, landed.remove(0)));
            break;
        }
    }
    drop(staged);
    drop(spool_dir);
    let (mut tx, perm, (sha256, size)) = filing.ok_or_else(|| {
        Error::Lifecycle("The upload waited too long to file its disc. Upload the disc again.".into())
    })?;
    let recorded = upload::record(
        &mut tx,
        &rt.blobs,
        perm.profile.id,
        &sha256,
        i64::try_from(size).unwrap_or(i64::MAX),
        Some(&filename).filter(|f| !f.is_empty()).map(String::as_str),
        count,
        principal.user_id,
    )
    .await?;
    let mut audit = AuditEvent::new(principal.actor_kind(), "ui", AUDIT_ACTION);
    audit.actor_id = principal.user_id;
    audit.tool = Some("POST /api/imaging/import".into());
    audit.profile_id = Some(perm.profile.id);
    audit.resource_type = Some("imaging_import".into());
    audit.resource_ids = Some(vec![recorded.import_id.to_string()]);
    write_audit(&mut tx, &audit).await?;
    tx.commit().await?;
    Ok(Json(json!({
        "import_id": recorded.import_id,
        "duplicate": recorded.duplicate,
        "job_id": recorded.job_id,
        "files": count,
    })))
}

/// How many times an upload holds its zip again when the hold's time came before the zip landed.
const HOLD_TRIES: usize = 3;

/// The profile the caller named resolved to another one during the upload.
fn profile_changed() -> Fail {
    Fail::Api(ApiError::new(
        StatusCode::CONFLICT,
        "profile_changed",
        "The profile changed during the upload. Upload the disc again.",
    ))
}

/// A folder upload's name: the folder the first part sits in (`CD/DICOM/IM1` is `CD.zip`), or the
/// file's own name when one file came alone.
fn folder_name(first: &str, parts: usize) -> String {
    let path: Vec<&str> = first
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect();
    match path.as_slice() {
        [top, _, ..] => format!("{top}.zip"),
        [only] if parts == 1 => (*only).to_string(),
        _ => "folder.zip".into(),
    }
}
