//! Jobs `import.fhir_bundle` and `import.apple_health` (`jobs/kinds/{fhir,apple_health}.py`): store
//! the uploaded file as a document, then import it, in one transaction.

use ownhealth_core::Error;
use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::documents::{NewDocument, create_document, create_document_without_reactivation};
use ownhealth_core::jobs::{Job, JobContext, JobError};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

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

pub async fn import_fhir_job(ctx: JobContext, job: Job) -> Result<Option<Value>, JobError> {
    let mime = if job.payload.get("format").and_then(Value::as_str) == Some("ndjson") {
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
        ownhealth_core::access::lock_profile_for_update(&mut tx, pid).await?;
    }
    let doc = document_for(&mut tx, &ctx.blobs, &job.payload, mime, "fhir").await?;
    let summary = crate::fhir::import_fhir_for_profile(&mut tx, &ctx.blobs, doc, approved_profile)
        .await
        .map_err(|e| match e {
            // malformed JSON or resource: a retry cannot help
            Error::Invalid(m) => JobError::permanent(format!("not a readable FHIR file: {m}")),
            other => JobError::from(other),
        })?;
    tx.commit().await?;
    Ok(Some(summary.to_value()))
}

pub async fn import_apple_health_job(ctx: JobContext, job: Job) -> Result<Option<Value>, JobError> {
    let mut tx = ctx.pool.begin().await?;
    let doc = document_for(&mut tx, &ctx.blobs, &job.payload, "application/zip", "apple_health").await?;
    let summary = crate::apple_health::import_apple_health(&mut tx, &ctx.blobs, doc)
        .await
        .map_err(|e| match e {
            Error::Upload(m) => JobError::permanent(m),
            Error::Invalid(m) => JobError::permanent(format!("not a readable Apple Health export: {m}")),
            other => JobError::from(other),
        })?;
    tx.commit().await?;
    Ok(Some(summary.to_value()))
}
