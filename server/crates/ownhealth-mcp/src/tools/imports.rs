//! Stage client bytes for a person to review, using the same transfer and approval as the browser.

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::NaiveDate;
use ownhealth_core::Error;
use ownhealth_core::derived_wearables as daily;
use ownhealth_core::documents::import_transfer::{
    self, BeginImport, CHUNK_BYTES_MAX, DOCUMENT_BYTES_MAX, DocumentFormat, FHIR_BYTES_MAX, FILE_BYTES_MAX,
    TransferAccess, TransferError, TransferStatus, VerifiedImport,
};
use ownhealth_core::mcp_receipts::{Receipt, ReceiptKey, TokenLock, lock_token};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{Answer, Call, ToolResult, ToolSpec};
use crate::{envelope::ToolError, limits, v2_contract as v2};

const BASE64_MAX: usize = CHUNK_BYTES_MAX.div_ceil(3) * 4;

fn begin_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "profile": v2::id_schema(),
            "request_id": uuid_schema(),
            "purpose": {"enum": ["document", daily::KIND]},
            "format": {"enum": ["pdf", "image", "fhir_json", "fhir_ndjson", "ccda", "clinical_archive_jsonl", daily::FORMAT],
                       "description": "Use image for PNG or JPEG. clinical_archive_jsonl uses the ownhealth.clinical-archive/v1 header, up to 8 MiB, and also needs read:sensitive."},
            "filename": {"type": "string", "minLength": 1, "maxLength": 255,
                         "description": "Base filename with extension."},
            "bytes": {"type": "integer", "minimum": 1, "maximum": DOCUMENT_BYTES_MAX},
            "sha256": {"type": "string", "pattern": "^[0-9a-f]{64}$",
                       "description": "Lowercase hex SHA-256 of the whole file."}
        },
        "required": ["profile", "request_id", "purpose", "format", "filename", "bytes", "sha256"],
        "if": {"properties": {"format": {"enum": ["fhir_json", "fhir_ndjson"]}}},
        "then": {"properties": {"bytes": {"maximum": FHIR_BYTES_MAX}}},
        "else": {
            "if": {"properties": {"format": {"const": ownhealth_core::archive::FORMAT}}},
            "then": {"properties": {"bytes": {"maximum": ownhealth_core::archive::MAX_BYTES}}},
            "else": {
                "if": {"properties": {"format": {"const": daily::FORMAT}}},
                "then": {"properties": {"bytes": {"maximum": daily::MAX_BYTES}}}
            }
        },
        "additionalProperties": false
    })
}

fn append_schema() -> Value {
    let mut schema = submit_schema();
    schema["properties"]["offset"] = json!({"type": "integer", "minimum": 0, "maximum": FILE_BYTES_MAX});
    schema["properties"]["bytes_base64"] = json!({
        "type": "string", "minLength": 4, "maxLength": BASE64_MAX,
        "description": "One chunk in standard padded base64. Maximum 512 KiB before encoding."
    });
    schema["required"] = json!(["profile", "transfer_id", "request_id", "offset", "bytes_base64"]);
    schema
}

fn submit_schema() -> Value {
    let mut schema = status_schema();
    schema["properties"]["request_id"] = uuid_schema();
    schema["required"] = json!(["profile", "transfer_id", "request_id"]);
    schema
}

fn status_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"profile": v2::id_schema(), "transfer_id": uuid_schema()},
        "required": ["profile", "transfer_id"],
        "additionalProperties": false
    })
}

fn uuid_schema() -> Value {
    json!({"type": "string", "format": "uuid", "minLength": 36, "maxLength": 36})
}

const fn spec(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    input_schema: fn() -> Value,
    read_only: bool,
) -> ToolSpec {
    ToolSpec {
        name,
        title,
        description,
        input_schema,
        any_scope: &["read:records", "read:wearables"],
        all_scopes: &["write:propose"],
        profile_bound: true,
        read_only,
    }
}

pub static BEGIN: ToolSpec = spec(
    "begin_import",
    "Start a file import",
    "Reserve encrypted staging for a document or daily wearable CSV. \
     Set purpose to document for a document file. For daily values, set purpose to wearable_derived_import and format to wearable_daily_csv. \
     Supply the filename, byte length and SHA-256. \
     Use transfer_id with append_import_chunk. Staging expires after 24 hours. \
     Each token can have four open transfers, including those waiting for review. \
     Requires an import role and write:propose, plus read:records for documents or read:wearables for CSV. \
     A glucose monitor export (LibreView or Dexcom Clarity CSV) or another device export is not a document: \
     ask the person to upload it in Import & review in the app, which reads its wall-clock times in their time zone.",
    begin_schema,
    false,
);

pub static APPEND: ToolSpec = spec(
    "append_import_chunk",
    "Send a file chunk",
    "Send a base64 chunk at the next byte offset. Use a new request_id for each chunk and reuse it \
     when retrying that chunk. The response gives the next offset and says when all bytes are present.",
    append_schema,
    false,
);

pub static SUBMIT: ToolSpec = spec(
    "submit_import",
    "Send a file for review",
    "Verify the staged file's format, length and SHA-256 and send it to Import & review. \
     Retrying returns the same proposal. Use a new request_id to get the current review state. \
     A reviewer must approve the file before it enters the document store.",
    submit_schema,
    false,
);

pub static CANCEL: ToolSpec = spec(
    "cancel_import",
    "Cancel a file import",
    "Discard a transfer you started with this token that is not submitted yet: its staged bytes are \
     erased and its staging slot is free at once. Use it after a checksum or format error, or for a file \
     you no longer want to send, then start again with begin_import. Cancelling twice gives the same answer. \
     A submitted transfer stays in Import & review until a person decides it.",
    status_schema,
    false,
);

pub static STATUS: ToolSpec = spec(
    "get_import_status",
    "Check a file import",
    "Check a transfer you started with this token. A staging transfer reports the next byte offset. \
     A submitted transfer reports whether it is queued for review, accepted or rejected. \
     An unsubmitted transfer returns unknown after 24 hours.",
    status_schema,
    true,
);

pub fn is_transfer(name: &str) -> bool {
    matches!(
        name,
        "begin_import" | "append_import_chunk" | "submit_import" | "get_import_status" | "cancel_import"
    )
}

fn field_error(message: &'static str) -> ToolError {
    ToolError::fix("bad_input", message, "Check the tool's input schema.")
}

fn transfer_error(error: TransferError) -> super::Fail {
    let (code, fix) = match error {
        TransferError::Core(Error::AccessDenied { .. }) => return v2::scope_missing().into(),
        TransferError::Core(error) => return error.into(),
        TransferError::Unknown | TransferError::Expired => {
            return ToolError::fix(
                "unknown",
                "This transfer is unavailable.",
                "Use an active transfer_id from begin_import on this profile.",
            )
            .into();
        }
        TransferError::Offset(offset) => {
            return ToolError::fix(
                "bad_input",
                "This chunk does not start at the next byte offset.",
                "Use next_offset from this response or get_import_status.",
            )
            .with("next_offset", json!(offset))
            .into();
        }
        TransferError::BadInput => ("bad_input", "Check filename, bytes and sha256 in the input schema."),
        TransferError::TooLarge => ("bad_input", "Check the declared bytes and the bytes_base64 chunk size."),
        TransferError::Quota => (
            "staging_quota",
            "Each token holds four transfers. Discard an unsubmitted one with cancel_import, or submit it; \
             an unsubmitted transfer also frees its slot 24 hours after begin_import. A submitted transfer \
             counts until a person decides it in Import & review.",
        ),
        TransferError::Incomplete => (
            "bad_input",
            "Send the remaining bytes from next_offset before submitting.",
        ),
        TransferError::Checksum => (
            "bad_input",
            "Discard this transfer with cancel_import, then start a new one with the SHA-256 of the complete file.",
        ),
        TransferError::Unsupported => (
            "bad_input",
            "Discard this transfer with cancel_import, then begin again with format pdf, image (PNG or JPEG), \
             fhir_json, fhir_ndjson, ccda, clinical_archive_jsonl or wearable_daily_csv and matching bytes. \
             A glucose monitor or other device export goes through Import & review in the app instead.",
        ),
        TransferError::DailyCsv(issue) => {
            return ToolError::fix("bad_input", issue.to_string(), "Use the Wearables daily CSV template.").into();
        }
        TransferError::ProviderTerms => ("vendor_terms", "Import the file in the Wearables page."),
        TransferError::Submitted => ("bad_input", "Check the submitted transfer with get_import_status."),
    };
    ToolError::fix(code, error.to_string(), fix).into()
}

async fn access(conn: &mut PgConnection, token: Uuid, profile: Uuid) -> ToolResult<TransferAccess> {
    TransferAccess::for_mcp_token(conn, token, profile)
        .await
        .map_err(|error| transfer_error(error.into()))
}

#[derive(Deserialize)]
struct Declaration {
    filename: String,
    format: DocumentFormat,
    purpose: String,
    bytes: i64,
    sha256: String,
}

fn fingerprint(args: &Map<String, Value>, id: Option<Uuid>) -> Result<[u8; 32], Error> {
    let mut arguments = args.clone();
    arguments.shift_remove("profile");
    arguments.shift_remove("request_id");
    if let Some(id) = id {
        arguments.insert("transfer_id".into(), json!(id));
    }
    let normalized = v2::canonical(Value::Object(arguments));
    Ok(Sha256::digest(serde_json::to_vec(&normalized)?).into())
}

async fn check_proposal_limit(conn: &mut PgConnection, token: Uuid, day: NaiveDate, max: i64) -> ToolResult<()> {
    if limits::usage(conn, token, day).await?.proposals >= max {
        return Err(ToolError::fix(
            "propose_cap",
            "This token has reached its daily proposal limit.",
            "Try again tomorrow.",
        )
        .into());
    }
    Ok(())
}

pub(super) type Verification = Result<Option<VerifiedImport>, TransferError>;

/// Keep the transfer lock through verification and commit. A retry returns its connection
/// to the pool before waiting for the active submit, including across server instances.
pub(super) async fn begin_submit(
    pool: &PgPool,
    token: Option<Uuid>,
    args: &Map<String, Value>,
) -> ToolResult<Transaction<'static, Postgres>> {
    let token = token.ok_or_else(v2::scope_missing)?;
    let id = v2::uuid_arg(args, "transfer_id")?;
    loop {
        let mut tx = pool.begin().await?;
        let claimed: bool = sqlx::query_scalar(
            "select pg_try_advisory_xact_lock(hashtextextended('ownhealth.import.submit:' ||
                $1::uuid::text || ':' || $2::uuid::text, 0))",
        )
        .bind(token)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if claimed {
            return Ok(tx);
        }
        tx.rollback().await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The preflight only reads. Roll back its savepoint to release the token, grant and row locks
/// before streaming the chunks. The outer transaction still holds the submit lock.
pub(super) async fn verify_submit(
    conn: &mut PgConnection,
    rt: &super::Runtime,
    principal: &ownhealth_core::access::Principal,
    args: &Map<String, Value>,
    lim: limits::Limits,
    day: NaiveDate,
) -> ToolResult<Verification> {
    let profile = args.get("profile").and_then(Value::as_str).ok_or_else(v2::bad_input)?;
    let token = principal.token_id.ok_or_else(v2::scope_missing)?;
    let id = v2::uuid_arg(args, "transfer_id")?;
    let request_id = v2::uuid_arg(args, "request_id")?;
    let fingerprint = fingerprint(args, Some(id))?;

    let mut preflight = conn.begin().await?;
    let profile = v2::require_profile(&mut preflight, principal, &rt.settings.secret_key, profile).await?;
    let profile_id = profile.profile.id;
    let lock = lock_token(&mut preflight, token).await?;
    let access = access(&mut preflight, token, profile_id).await?;
    let state = import_transfer::inspect(&mut preflight, &access, id)
        .await
        .map_err(transfer_error)?;
    let key = ReceiptKey {
        tool: SUBMIT.name,
        profile_id,
        request_id,
        fingerprint: &fingerprint,
    };
    let staged = if matches!(state, TransferStatus::Staging { .. })
        && matches!(lock.receipt(&mut preflight, &key).await?, Receipt::New)
    {
        check_proposal_limit(&mut preflight, token, day, lim.proposals_per_day).await?;
        Some(import_transfer::prepare_queue(&mut preflight, &access, id).await)
    } else {
        None
    };
    preflight.rollback().await?;
    Ok(match staged {
        Some(Ok(staged)) => staged.verify(conn, &rt.blobs).await.map(Some),
        Some(Err(error)) => Err(error),
        None => Ok(None),
    })
}

pub(super) async fn write(
    call: &mut Call<'_>,
    verification: Verification,
    lock: &TokenLock,
    day: NaiveDate,
) -> ToolResult<Answer> {
    let profile_id = call.profile_id()?;
    let token = call.principal.token_id.ok_or_else(v2::scope_missing)?;
    let access = access(call.conn, token, profile_id).await?;
    let tool = call.tool.as_str();
    let id = (tool != BEGIN.name)
        .then(|| v2::uuid_arg(&call.args, "transfer_id"))
        .transpose()?;
    if let Some(id) = id.filter(|_| tool == CANCEL.name) {
        import_transfer::cancel(call.conn, &access, id)
            .await
            .map_err(transfer_error)?;
        return answer(json!({"transfer_id": id, "status": "cancelled"}));
    }
    let submit = match id {
        Some(id) if tool == APPEND.name => {
            import_transfer::check_owner(call.conn, &access, id)
                .await
                .map_err(transfer_error)?;
            None
        }
        Some(id) => Some(
            import_transfer::inspect(call.conn, &access, id)
                .await
                .map_err(transfer_error)?,
        ),
        None => None,
    };
    if tool == BEGIN.name && call.arg_str("format") == Some(ownhealth_core::archive::FORMAT) {
        access
            .require_archive_access()
            .map_err(|error| transfer_error(error.into()))?;
    }
    let key = ReceiptKey {
        tool,
        profile_id,
        request_id: v2::uuid_arg(&call.args, "request_id")?,
        fingerprint: &fingerprint(&call.args, id)?,
    };
    match lock.receipt(call.conn, &key).await? {
        Receipt::Replay(mut data) => {
            if tool == BEGIN.name {
                let id = serde_json::from_value(data["transfer_id"].clone()).map_err(Error::from)?;
                let state = import_transfer::inspect(call.conn, &access, id)
                    .await
                    .map_err(transfer_error)?;
                data["next_offset"] = match state {
                    TransferStatus::Staging { next_offset } => json!(next_offset),
                    _ => call.args["bytes"].clone(),
                };
                data["status"] = serde_json::to_value(state).map_err(Error::from)?["status"].take();
            }
            return answer(data);
        }
        Receipt::Conflict => return Err(v2::idempotency_conflict().into()),
        Receipt::New => {}
    }

    let mut proposals = 0;
    let data = match id {
        None => {
            let input: Declaration =
                serde_json::from_value(Value::Object(call.args.clone())).map_err(|_| v2::bad_input())?;
            let kind = input.format.kind();
            let expected_purpose = match kind {
                import_transfer::ImportKind::WearableDerivedImport => daily::KIND,
                _ => "document",
            };
            if input.purpose != expected_purpose {
                return Err(field_error("purpose and format must describe the same file kind.").into());
            }
            let staged = import_transfer::begin_document(
                call.conn,
                &call.rt.blobs,
                &access,
                BeginImport {
                    kind,
                    filename: &input.filename,
                    bytes: input.bytes,
                    sha256: &input.sha256,
                    timezone: None,
                },
                input.format,
            )
            .await
            .map_err(transfer_error)?;
            json!({
                "transfer_id": staged.upload_id, "status": "staging", "chunk_bytes_max": staged.chunk_bytes_max,
                "next_offset": staged.next_offset, "expires_at": staged.expires_at
            })
        }
        Some(id) if tool == APPEND.name => {
            let offset = call.args["offset"].as_i64().ok_or_else(v2::bad_input)?;
            let bytes = STANDARD
                .decode(call.arg_str("bytes_base64").unwrap_or_default())
                .map_err(|_| field_error("bytes_base64 must use standard padded base64."))?;
            let progress = import_transfer::append(call.conn, &call.rt.blobs, &access, id, offset, &bytes)
                .await
                .map_err(transfer_error)?;
            json!({"transfer_id": id, "next_offset": progress.next_offset, "complete": progress.complete})
        }
        Some(id) => {
            let state = submit.ok_or_else(|| Error::Other(anyhow::anyhow!("Missing submit state")))?;
            let (proposal, status) = match state {
                TransferStatus::Staging { .. } => {
                    check_proposal_limit(call.conn, token, day, call.limits.proposals_per_day).await?;
                    let verified = verification
                        .map_err(transfer_error)?
                        .ok_or_else(|| Error::Other(anyhow::anyhow!("Missing submit verification")))?;
                    let queued = import_transfer::queue_verified(call.conn, &access, verified)
                        .await
                        .map_err(transfer_error)?;
                    proposals = 1;
                    (queued.proposal_id, "queued_for_review")
                }
                TransferStatus::QueuedForReview { proposal_id } => (proposal_id, "queued_for_review"),
                TransferStatus::Accepted { proposal_id } => (proposal_id, "accepted"),
                TransferStatus::Rejected { proposal_id } => (proposal_id, "rejected"),
            };
            json!({
                "transfer_id": id, "proposal_id": proposal, "status": status,
                "review_url": format!("{}/import-review?item={proposal}", call.rt.settings.base_url.trim_end_matches('/'))
            })
        }
    };
    lock.record(call.conn, &key, &data).await?;
    let mut answer = answer(data)?;
    answer.counters.proposals = proposals;
    Ok(answer)
}

pub async fn status(call: &mut Call<'_>) -> ToolResult<Answer> {
    let profile = call.profile_id()?;
    let token = call.principal.token_id.ok_or_else(v2::scope_missing)?;
    let access = access(call.conn, token, profile).await?;
    let id = v2::uuid_arg(&call.args, "transfer_id")?;
    let status = import_transfer::inspect(call.conn, &access, id)
        .await
        .map_err(transfer_error)?;
    let proposal = match status {
        TransferStatus::Staging { .. } => None,
        TransferStatus::QueuedForReview { proposal_id }
        | TransferStatus::Accepted { proposal_id }
        | TransferStatus::Rejected { proposal_id } => Some(proposal_id),
    };
    let mut data = serde_json::to_value(status).map_err(Error::from)?;
    data["transfer_id"] = json!(id);
    let mut answer = answer(data)?;
    let ids = std::iter::once(id).chain(proposal).map(|id| id.to_string()).collect();
    answer.audit_resources = Some((import_transfer::REF_TABLE, ids));
    Ok(answer)
}

fn answer(data: Value) -> ToolResult<Answer> {
    let Value::Object(data) = data else {
        return Err(Error::Other(anyhow::anyhow!("Invalid document transfer receipt")).into());
    };
    let mut answer = Answer::new(data);
    answer.prune = false;
    Ok(answer)
}
