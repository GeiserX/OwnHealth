//! "A document arrives": the one entry point every inbox calls (email, watched folder, Paperless,
//! share target, iOS Shortcut), ingestion.md 2 and 3.
//!
//! The bytes are already in the blob store, landed under the caller's write claim in the same
//! transaction (`store_arrival`, `store_bytes`, `blobs::land_claimed`). An account export (a Garmin,
//! Strava or Fitbit archive) also needs its export key, which the caller takes before the claim
//! (`export_of`, `lock_arrival`): a file claim comes after every export key in the lock order
//! (`lock_set`). `arrive` then runs, in that transaction:
//!
//! 1. the source's own id (Message-ID, Paperless id, path) seen before: stop (`AlreadySeen`), and when
//!    the earlier copy was released, queue the removal of this one (`blobs::queue_removal`);
//! 2. claim the bytes for writing (`blobs::claim`) and read them under the claim, so no removal can
//!    take the file between this read and the commit of the rows that name it;
//!    then sniff the kind; a kind nobody imports is remembered and listed, not processed (`Unsupported`);
//! 3. exact file hash for the profile: one more `document_source` row on the existing document, stop
//!    (`Duplicate`), unless its import ended because it waited too long for space: then it starts again;
//! 4. enqueue the importer: `import.pdf` for PDFs and images (classify, text layer first, OCR or
//!    pending for pages without one, extraction, review queue), the structured importers otherwise.
//!
//! The near-duplicate check (dedup level 2) runs inside `import.pdf` once the pages exist, and the
//! observation match (level 3) when rows are routed. Quarantined mail never comes here until a person
//! releases it.

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::blobs::{BlobOwner, BlobStore, ClaimMode, claim, land_claimed, queue_removal, sha256_hex_to_bytes};
use crate::dedup::{record_item, seen_item};
use crate::documents::{NewDocument, UploadKind, create_document, job_kind, mime, projected_export, sniff_reader};
use crate::error::{Error, Result};
use crate::ids::token_hex;
use crate::jobs::{EnqueueOptions, enqueue, pdf_import_stopped_waiting};

/// The OCR job (lane C) on the `ocr` queue: `{document_id, pages: [i32], why}`.
pub const OCR_JOB: &str = "ocr.document";

#[derive(Debug, Clone, PartialEq)]
pub struct Arrival<'a> {
    pub household_id: Uuid,
    /// The profile the routing rule picked (sender rule, subfolder, Paperless rule, token binding).
    pub profile_id: Uuid,
    pub source_id: Option<Uuid>,
    /// `document_source.channel`: email | folder | paperless | share | shortcut | upload | ...
    pub channel: &'a str,
    /// Where it came from, never content: Message-ID, Paperless document id, file name.
    pub source_ref: Option<&'a str>,
    /// The per-source dedup key (`source_item.external_id`); needs `source_id`.
    pub external_id: Option<&'a str>,
    /// As sent; untrusted text.
    pub filename: Option<&'a str>,
    pub sha256: &'a str,
    pub size: i64,
    /// The locked original of an unlocked password PDF.
    pub derived_from: Option<Uuid>,
}

impl<'a> Arrival<'a> {
    pub fn new(household_id: Uuid, profile_id: Uuid, channel: &'a str, sha256: &'a str, size: i64) -> Self {
        Arrival {
            household_id,
            profile_id,
            source_id: None,
            channel,
            source_ref: None,
            external_id: None,
            filename: None,
            sha256,
            size,
            derived_from: None,
        }
    }
}

/// What happened to one arrival.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Arrived {
    /// The source handed us this item before.
    AlreadySeen { document_id: Option<Uuid> },
    /// The same bytes are already a document of this profile.
    Duplicate { document_id: Uuid },
    /// An import job was queued (or one for these bytes is queued already: `job_id` None). Structured
    /// imports make their own document, so `document_id` is None for them.
    Queued {
        document_id: Option<Uuid>,
        kind: UploadKind,
        job_id: Option<i64>,
    },
    /// Stored and remembered, not processed: nothing imports this kind.
    Unsupported { kind: UploadKind },
}

/// The export kind an arrival of these bytes imports as (`garmin`, `strava`, `fitbit_takeout`), read
/// the way `arrive` reads them. Only zip archives are exports.
pub fn export_of(filename: &str, reader: impl std::io::Read + std::io::Seek) -> Result<Option<&'static str>> {
    Ok(projected_export(sniff_reader(filename, reader)?))
}

/// Take the export keys of arrivals to `profile`, under the profile row in share mode, before the
/// transaction claims their bytes: the lock order puts export keys before file claims, so an import
/// that holds its key and asks for the claim of the same file cannot wait for this transaction while
/// it waits for that import. `arrive` then finds the key held and never waits for it.
pub async fn lock_arrival<'f>(
    conn: &mut PgConnection,
    profile: Uuid,
    exports: impl IntoIterator<Item = &'f str>,
) -> Result<()> {
    let mut set = crate::lock_set::LockSet::new();
    let mut any = false;
    for flag in exports {
        set.export(profile, flag);
        any = true;
    }
    if any {
        set.profile(profile, crate::lock_set::RowMode::Share)
            .acquire(conn)
            .await?;
    }
    Ok(())
}

/// [`lock_arrival`] for an item of a source that names it (`source_item.external_id`): an item the
/// source handed over before arrives as `AlreadySeen`, which reads no export key, so it takes none and
/// never waits for a running import. A source item is never forgotten while its source lives, so
/// `arrive` finds it seen too.
pub async fn lock_arrival_unless_seen<'f>(
    conn: &mut PgConnection,
    profile: Uuid,
    source_id: Uuid,
    external_id: &str,
    exports: impl IntoIterator<Item = &'f str>,
) -> Result<()> {
    if seen_item(&mut *conn, source_id, external_id).await?.is_some() {
        return Ok(());
    }
    lock_arrival(conn, profile, exports).await
}

/// Store bytes that arrive for `profile`: their export key first (`lock_arrival`), then the bytes under
/// this transaction's write claim (`store_bytes`). Returns `(sha256 hex, size)`.
pub async fn store_arrival(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    profile: Uuid,
    filename: Option<&str>,
    data: Vec<u8>,
) -> Result<(String, u64)> {
    let export = export_of(filename.unwrap_or(""), std::io::Cursor::new(&data[..]))?;
    lock_arrival(&mut *conn, profile, export).await?;
    store_bytes(conn, blobs, BlobOwner::Profile(profile), data).await
}

/// Put `owner`'s bytes in the blob store, in the transaction whose rows will name them: they are staged
/// off the async runtime, then land under this transaction's write claim (`blobs::land_claimed`), which
/// holds until it ends. Returns `(sha256 hex, size)`.
pub async fn store_bytes(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    owner: BlobOwner,
    data: Vec<u8>,
) -> Result<(String, u64)> {
    let store = blobs.clone();
    let staged = tokio::task::spawn_blocking(move || store.stage(owner, &data[..]))
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("blob write task failed: {e}")))??;
    land_claimed(conn, owner, staged).await
}

async fn sniff_blob(blobs: &BlobStore, owner: BlobOwner, sha256: &str, filename: String) -> Result<UploadKind> {
    let (blobs, sha256) = (blobs.clone(), sha256.to_string());
    tokio::task::spawn_blocking(move || -> Result<UploadKind> {
        sniff_reader(&filename, blobs.open_seek(owner, &sha256)?)
    })
    .await
    .map_err(|e| Error::Other(anyhow::anyhow!("sniff task failed: {e}")))?
}

async fn remember(conn: &mut PgConnection, a: &Arrival<'_>, document_id: Option<Uuid>) -> Result<()> {
    if let (Some(source_id), Some(ext)) = (a.source_id, a.external_id) {
        record_item(
            conn,
            source_id,
            ext,
            Some(a.sha256),
            document_id,
            None,
            Some(a.profile_id),
        )
        .await?;
    }
    Ok(())
}

/// A previously imported account export can match the next arrival by its raw hash, even when its
/// new inbox ID differs. The original archive has already been released, so release this copy too.
async fn export_duplicate(conn: &mut PgConnection, a: &Arrival<'_>) -> Result<Option<Arrived>> {
    let (Some(source), Some(ext)) = (a.source_id, a.external_id) else {
        return Ok(None);
    };
    let hash = sha256_hex_to_bytes(a.sha256)?;
    let prior: Option<Option<Uuid>> = sqlx::query_scalar(
        "select i.document_id from source_item i left join document d on d.id = i.document_id \
         where i.source_id = $1 and i.profile_id = $2 and i.blob_sha256 = $3 and i.raw_released_at is not null \
         and (i.document_id is null or (d.profile_id = $2 and d.status = 'active')) \
         order by i.seen_at desc limit 1",
    )
    .bind(source)
    .bind(a.profile_id)
    .bind(&hash)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(document_id) = prior else {
        return Ok(None);
    };
    remember(&mut *conn, a, document_id).await?;
    sqlx::query(
        "update source_item set raw_released_at = now() \
         where source_id = $1 and external_id = $2 and profile_id = $3 and blob_sha256 = $4",
    )
    .bind(source)
    .bind(ext)
    .bind(a.profile_id)
    .bind(hash)
    .execute(&mut *conn)
    .await?;
    queue_removal(conn, a.household_id, a.profile_id, a.sha256).await?;
    Ok(Some(match document_id {
        Some(document_id) => Arrived::Duplicate { document_id },
        None => Arrived::AlreadySeen { document_id: None },
    }))
}

/// The export key of `profile` that the caller took before it claimed the bytes (`lock_arrival`). This
/// transaction already claims them, so it never waits for the key here: a key it does not hold is an
/// error, not a wait. A duplicate arrival queues the removal of its raw copy (`blobs::queue_removal`):
/// it holds a write claim of the bytes, and the removal runs in a transaction of its own.
async fn require_export(conn: &mut PgConnection, profile: Uuid, flag: &str) -> Result<()> {
    if !crate::lock_set::holds_export(conn, profile, flag).await? {
        return Err(Error::Other(anyhow::anyhow!(
            "a {flag} export arrived without its export key: take it before the bytes (arrive::lock_arrival)"
        )));
    }
    Ok(())
}

/// One arrival, in the caller's transaction. See the module docs for the steps.
pub async fn arrive(conn: &mut PgConnection, blobs: &BlobStore, a: &Arrival<'_>) -> Result<Arrived> {
    if a.external_id.is_some() && a.source_id.is_none() {
        return Err(Error::Invalid("an external_id needs its source_id".into()));
    }
    if let (Some(source_id), Some(ext)) = (a.source_id, a.external_id)
        && let Some(item) = seen_item(&mut *conn, source_id, ext).await?
    {
        // The earlier copy was released, and storing this arrival put it back: its removal reads the
        // holders again in a job of its own, after this transaction.
        if item.raw_released_at.is_some()
            && item.profile_id == Some(a.profile_id)
            && item.blob_sha256.as_deref() == Some(sha256_hex_to_bytes(a.sha256)?.as_slice())
        {
            queue_removal(&mut *conn, a.household_id, a.profile_id, a.sha256).await?;
        }
        return Ok(Arrived::AlreadySeen {
            document_id: item.document_id,
        });
    }
    // Every branch below writes a row that names the bytes: claim them first, then read them, so the
    // file this read finds stays until the rows commit. A file a removal took before the claim is not
    // found here, and nothing names it.
    claim(&mut *conn, BlobOwner::Profile(a.profile_id), a.sha256, ClaimMode::Write).await?;
    let filename = a.filename.unwrap_or("").to_string();
    let kind = sniff_blob(blobs, BlobOwner::Profile(a.profile_id), a.sha256, filename.clone()).await?;
    if let Some(flag) = projected_export(kind) {
        // Hold the import's lock while registering the raw hash, so a duplicate arrival that
        // shares the running job cannot register a new holder after that job releases the hash.
        require_export(&mut *conn, a.profile_id, flag).await?;
        if let Some(duplicate) = export_duplicate(&mut *conn, a).await? {
            return Ok(duplicate);
        }
    }
    match kind {
        "pdf" | "image" => {
            let m = mime(kind).unwrap_or_else(|| image_mime(&filename));
            let r = create_document(
                &mut *conn,
                &NewDocument {
                    filename: a.filename,
                    channel: a.channel,
                    source_ref: a.source_ref,
                    source_id: a.source_id,
                    derived_from: a.derived_from,
                    ..NewDocument::upload(a.household_id, Some(a.profile_id), a.sha256, m, a.size)
                },
            )
            .await?;
            remember(&mut *conn, a, Some(r.id)).await?;
            // as for an upload (`documents::dispatch_upload`): the file of an import that ended for want of
            // space starts it again, but no arrival comes from a clinical archive
            let again = !(r.created || r.reactivated);
            if again && !pdf_import_stopped_waiting(&mut *conn, r.id, false, None).await? {
                return Ok(Arrived::Duplicate { document_id: r.id });
            }
            let mut payload = json!({
                "document_id": r.id.to_string(),
                "profile_id": a.profile_id.to_string(),
                "household_id": a.household_id.to_string(),
            });
            let mut key = format!("import.pdf:{}", r.id);
            if r.reactivated || again {
                payload["force"] = json!(true);
            }
            if r.reactivated {
                key = format!("{key}:reupload:{}", token_hex(4));
            }
            let mut sp = conn.begin().await?;
            let job_id = enqueue(&mut sp, "import.pdf", &payload, EnqueueOptions::dedupe(&key)).await?;
            // No job: an import of this file is queued or running, because another arrival was first or it is
            // older than the one that ended. With a job, look again: two arrivals can both find the ended
            // import, for they share the file's claim. The key held this one until the other committed, but
            // not when the other's import has ended by then, and that import shows only now. A lock of the
            // document would hold it too, but a mail claims the file of its next attachment after this one,
            // and no file lock comes after a document row (`lock_set`).
            if again && (job_id.is_none() || !pdf_import_stopped_waiting(&mut sp, r.id, false, job_id).await?) {
                sp.rollback().await?;
                return Ok(Arrived::Duplicate { document_id: r.id });
            }
            sp.commit().await?;
            Ok(Arrived::Queued {
                document_id: Some(r.id),
                kind,
                job_id,
            })
        }
        _ => match job_kind(kind) {
            None => {
                remember(&mut *conn, a, None).await?;
                Ok(Arrived::Unsupported { kind })
            }
            Some(job) => {
                let mut payload = json!({
                    "profile_id": a.profile_id.to_string(),
                    "household_id": a.household_id.to_string(),
                    "blob_sha256": a.sha256,
                    "filename": filename,
                    "channel": a.channel,
                });
                if kind == "fhir_ndjson" {
                    payload["format"] = json!("ndjson");
                }
                if let Some(s) = a.source_id {
                    payload["source_id"] = Value::String(s.to_string());
                }
                let key = format!("{job}:{}:{}", a.profile_id, a.sha256);
                let job_id = enqueue(&mut *conn, job, &payload, EnqueueOptions::dedupe(&key)).await?;
                remember(&mut *conn, a, None).await?;
                Ok(Arrived::Queued {
                    document_id: None,
                    kind,
                    job_id,
                })
            }
        },
    }
}

/// Send unread pages of a document to the OCR queue (the `ocr` compose profile is on) and mark the
/// document `ocr_state = 'queued'`. Called by `import.pdf` instead of filing a `pending_document`.
pub async fn enqueue_ocr(conn: &mut PgConnection, document_id: Uuid, pages: &[i32], why: &str) -> Result<Option<i64>> {
    sqlx::query("update document set ocr_state = 'queued' where id = $1")
        .bind(document_id)
        .execute(&mut *conn)
        .await?;
    let key = format!("{OCR_JOB}:{document_id}");
    Ok(enqueue(
        conn,
        OCR_JOB,
        &json!({"document_id": document_id.to_string(), "pages": pages, "why": why}),
        EnqueueOptions {
            queue: "ocr",
            dedupe_key: Some(&key),
            ..Default::default()
        },
    )
    .await?)
}

/// Set `document.ocr_state` (lane C moves it through running, done and failed; `import.pdf` sets
/// `off` for a scan that waits because the profile is off).
pub async fn set_ocr_state(conn: &mut PgConnection, document_id: Uuid, state: &str) -> Result<()> {
    sqlx::query("update document set ocr_state = $2 where id = $1")
        .bind(document_id)
        .bind(state)
        .execute(conn)
        .await?;
    Ok(())
}

/// The mime of an image by its name: PNG, HEIC/HEIF (iPhone photos), JPEG otherwise.
pub(crate) fn image_mime(filename: &str) -> &'static str {
    let name = filename.to_lowercase();
    if name.ends_with(".png") {
        "image/png"
    } else if name.ends_with(".heic") || name.ends_with(".heif") {
        "image/heic"
    } else {
        "image/jpeg"
    }
}

#[cfg(test)]
mod tests {
    use super::image_mime;

    #[test]
    fn images_are_labelled_by_their_name() {
        assert_eq!(image_mime("IMG_0042.HEIC"), "image/heic");
        assert_eq!(image_mime("scan.heif"), "image/heic");
        assert_eq!(image_mime("page.PNG"), "image/png");
        assert_eq!(image_mime("photo.jpg"), "image/jpeg");
        assert_eq!(image_mime(""), "image/jpeg");
    }
}
