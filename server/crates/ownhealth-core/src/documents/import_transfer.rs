//! Encrypted staging for reviewed imports. Callers commit each mutation with its audit and
//! MCP receipt. Staging never creates a document or starts a job.

use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

use crate::access::{
    Permission, Principal, effective_permission, live_mcp_principal, lock_own_permission, lock_profile_for_share,
    review_mcp_principal, review_mcp_principal_hint,
};
use crate::audit::{AuditEvent, write_audit};
use crate::blobs::{BlobOwner, BlobStore, Claim, create_locked_private, holders};
use crate::derived_wearables as daily;
use crate::jobs::{EnqueueOptions, JobError, enqueue, register_handler};
use crate::keys::{Dek, HEADER, RECORD, SealedReader, Sealer, Slot};
use crate::providers::Reader;
use crate::review::{
    ChangeDraft, ChangeOp, MCP_CHANGE_KIND, McpChange, ReviewItem, ReviewItemIn, create_item, shows_mcp_change,
};
use crate::{Error, Result};

use super::{IntakePolicy, StoredFile, UploadKind, dispatch_classified_uploads, file_opens};

pub const CHUNK_BYTES_MAX: usize = 512 * 1024;
pub const FILE_BYTES_MAX: i64 = 4 * 1024 * 1024 * 1024;
pub const DOCUMENT_BYTES_MAX: i64 = 256 * 1024 * 1024;
/// FHIR verification and the importer parse JSON, so these transfers have a lower memory bound.
pub const FHIR_BYTES_MAX: i64 = 64 * 1024 * 1024;
pub const TRANSFERS_PER_TOKEN: i64 = 4;
pub const TRANSFERS_PER_HOUSEHOLD: i64 = 12;
pub const STAGED_BYTES_PER_TOKEN: i64 = 6 * 1024 * 1024 * 1024;
pub const STAGED_BYTES_PER_HOUSEHOLD: i64 = 12 * 1024 * 1024 * 1024;

pub const REVIEW_RECORD_KIND: &str = "inbox_import";
pub const REF_TABLE: &str = "import_transfer";

/// The log action of an upload that a person accepted.
const APPLIED: &str = "mcp_change_apply";
/// The log action of a part of an upload. Its arguments hold the size of the part.
const APPENDED: &str = "import_append";
/// The agent tool that sends a part of an upload. The length of its arguments is the size of the part, so neither the
/// ZIP nor the session report shows it (#599). The stored entry keeps it.
pub const APPEND_TOOL: &str = "append_import_chunk";
const CLEANUP_JOB: &str = "blobs.settle_reviewed";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportKind {
    Document,
    Wearables,
    Genome,
    WearableDerivedImport,
}

impl ImportKind {
    fn name(self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Wearables => "wearables",
            Self::Genome => "genome",
            Self::WearableDerivedImport => daily::KIND,
        }
    }

    fn parse(stored: &str) -> Result<Self> {
        match stored {
            "document" => Ok(Self::Document),
            "wearables" => Ok(Self::Wearables),
            "genome" => Ok(Self::Genome),
            daily::KIND => Ok(Self::WearableDerivedImport),
            _ => Err(Error::Other(anyhow::anyhow!("Invalid stored import kind"))),
        }
    }

    fn allowed_scope(self, perm: &Permission) -> Option<&'static str> {
        let scopes: &[&str] = match self {
            Self::Document => &["read:labs", "read:records", "read:vitals"],
            Self::Wearables | Self::WearableDerivedImport => &["read:wearables"],
            Self::Genome => &["read:genome"],
        };
        scopes.iter().copied().find(|scope| perm.has(scope))
    }

    fn for_format(format: &str) -> Option<Self> {
        Some(match format {
            "pdf" | "image" | "fhir_json" | "fhir_ndjson" | "ccda" | crate::archive::FORMAT => Self::Document,
            "fit" | "fit_gz" | "apple_health_zip" | "garmin_zip" | "strava_zip" | "fitbit_takeout"
            | "gadgetbridge_db" | "libreview_csv" | "dexcom_clarity_csv" => Self::Wearables,
            "genome_facts" => Self::Genome,
            daily::FORMAT => Self::WearableDerivedImport,
            _ => return None,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("The transfer is unavailable.")]
    Unknown,
    #[error("The transfer has expired.")]
    Expired,
    #[error("The transfer declaration is invalid.")]
    BadInput,
    #[error("The upload or chunk exceeds the allowed size.")]
    TooLarge,
    #[error("The upload staging quota has been reached.")]
    Quota,
    #[error("The next chunk must start at offset {0}.")]
    Offset(i64),
    #[error("The transfer is incomplete.")]
    Incomplete,
    #[error("The upload does not match its declared checksum.")]
    Checksum,
    #[error("The upload does not match a supported import format for this kind.")]
    Unsupported,
    #[error("The transfer has already been submitted.")]
    Submitted,
    #[error(transparent)]
    DailyCsv(#[from] daily::CsvIssue),
    #[error("The CSV includes an input provider whose data cannot be processed by agents.")]
    ProviderTerms,
    #[error(transparent)]
    Core(#[from] Error),
}

impl From<sqlx::Error> for TransferError {
    fn from(error: sqlx::Error) -> Self {
        Self::Core(error.into())
    }
}

type TransferResult<T> = std::result::Result<T, TransferError>;

#[derive(Serialize, Deserialize)]
struct Metadata {
    filename: String,
    timezone: Option<String>,
    sha256: [u8; 32],
    #[serde(default)]
    format: Option<DocumentFormat>,
}

/// Formats accepted by the MCP document import. The loader still parses and reviews the
/// contents after approval.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentFormat {
    Pdf,
    Image,
    FhirJson,
    FhirNdjson,
    Ccda,
    WearableDailyCsv,
    ClinicalArchiveJsonl,
}

impl DocumentFormat {
    pub fn kind(self) -> ImportKind {
        match self {
            Self::WearableDailyCsv => ImportKind::WearableDerivedImport,
            _ => ImportKind::Document,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Image => "image",
            Self::FhirJson => "fhir_json",
            Self::FhirNdjson => "fhir_ndjson",
            Self::Ccda => "ccda",
            Self::WearableDailyCsv => daily::FORMAT,
            Self::ClinicalArchiveJsonl => crate::archive::FORMAT,
        }
    }

    fn matches(self, filename: &str, mut reader: impl Read + Seek) -> Result<bool> {
        match self {
            Self::WearableDailyCsv => Ok(filename.to_ascii_lowercase().ends_with(".csv")),
            Self::FhirJson | Self::FhirNdjson => {
                let ndjson = matches!(self, Self::FhirNdjson);
                match crate::fhir::file::verify(BufReader::new(reader), ndjson) {
                    Ok(()) => Ok(true),
                    Err(Error::Invalid(_)) => Ok(false),
                    Err(error) => Err(error),
                }
            }
            Self::Pdf | Self::Ccda => Ok(super::sniff_reader(filename, reader)? == self.name()),
            Self::Image => {
                if super::sniff_reader(filename, &mut reader)? != self.name() {
                    return Ok(false);
                }
                reader.rewind()?;
                let mut head = Vec::with_capacity(8);
                reader.take(8).read_to_end(&mut head)?;
                let name = filename.to_ascii_lowercase();
                Ok((name.ends_with(".png") && head.starts_with(b"\x89PNG\r\n\x1a\n"))
                    || ((name.ends_with(".jpg") || name.ends_with(".jpeg")) && head.starts_with(b"\xff\xd8\xff")))
            }
            Self::ClinicalArchiveJsonl => crate::archive::valid_archive(reader),
        }
    }
}

pub struct BeginImport<'a> {
    pub kind: ImportKind,
    pub filename: &'a str,
    pub bytes: i64,
    pub sha256: &'a str,
    /// The caller normalizes the zone with the same helper as multipart uploads.
    pub timezone: Option<&'a str>,
}

#[derive(PartialEq, sqlx::FromRow)]
struct Transfer {
    id: Uuid,
    kind: String,
    archive_access_required: bool,
    metadata: Vec<u8>,
    expected_bytes: i64,
    next_offset: i64,
    expired: bool,
    proposal_id: Option<Uuid>,
    review_status: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Staging {
    pub upload_id: Uuid,
    pub chunk_bytes_max: usize,
    pub next_offset: i64,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub upload_id: Uuid,
    pub next_offset: i64,
    pub complete: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedImport {
    pub upload_id: Uuid,
    pub proposal_id: Uuid,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TransferStatus {
    Staging { next_offset: i64 },
    QueuedForReview { proposal_id: Uuid },
    Rejected { proposal_id: Uuid },
    Accepted { proposal_id: Uuid },
}

/// A live token and its locked, ordinary grant. Resolve this before consulting a receipt.
pub struct TransferAccess {
    principal: Principal,
    permission: Permission,
    token_id: Uuid,
    mcp_formats_only: bool,
}

impl TransferAccess {
    pub async fn for_token(conn: &mut PgConnection, token_id: Uuid, profile_id: Uuid) -> Result<Self> {
        // the profile before the token and the account, as a closure of the login takes them
        lock_profile_for_share(conn, profile_id).await?;
        let principal = live_mcp_principal(conn, token_id).await?.ok_or_else(missing_scope)?;
        let permission = lock_own_permission(conn, &principal, profile_id).await?;
        if !permission.can("import") || !permission.has("write:propose") {
            return Err(missing_scope());
        }
        Ok(Self {
            principal,
            permission,
            token_id,
            mcp_formats_only: false,
        })
    }

    pub fn can_stage_mcp_import(permission: &Permission) -> bool {
        permission.has_ordinary_grant
            && permission.can("import")
            && permission.own_scopes.contains("write:propose")
            && (permission.own_scopes.contains("read:records") || permission.own_scopes.contains("read:wearables"))
    }

    pub async fn for_mcp_token(conn: &mut PgConnection, token_id: Uuid, profile_id: Uuid) -> Result<Self> {
        let mut access = Self::for_token(conn, token_id, profile_id).await?;
        if !Self::can_stage_mcp_import(&access.permission) {
            return Err(missing_scope());
        }
        access.mcp_formats_only = true;
        Ok(access)
    }

    pub fn require_archive_access(&self) -> Result<()> {
        if self.permission.may_read_sensitive("read:records") {
            Ok(())
        } else {
            Err(missing_scope())
        }
    }

    pub fn scope(&self, kind: ImportKind) -> Result<&'static str> {
        kind.allowed_scope(&self.permission).ok_or_else(missing_scope)
    }
}

fn missing_scope() -> Error {
    Error::access_denied("scope_missing", "This grant cannot stage an import of this kind.")
}

fn associated_data(id: Uuid, offset: Option<i64>) -> String {
    match offset {
        Some(offset) => format!("ownhealth import transfer {id} offset {offset}"),
        None => format!("ownhealth import transfer {id} metadata"),
    }
}

async fn lookup_profile_key(blobs: &BlobStore, profile_id: Uuid, create: bool) -> Result<Option<Arc<Dek>>> {
    let keys = blobs
        .keyring()
        .ok_or_else(|| Error::Other(anyhow::anyhow!("Encrypted import staging needs a keyring")))?;
    Ok(tokio::task::spawn_blocking(move || keys.dek(profile_id, create))
        .await
        .map_err(|error| Error::Other(error.into()))??)
}

async fn profile_key(blobs: &BlobStore, profile_id: Uuid, create: bool) -> Result<Arc<Dek>> {
    lookup_profile_key(blobs, profile_id, create)
        .await?
        .ok_or_else(|| Error::Other(anyhow::anyhow!("The import transfer profile key is unavailable")))
}

fn declaration(input: &BeginImport<'_>) -> TransferResult<[u8; 32]> {
    if input.filename.trim().is_empty()
        || input.filename.len() > 255
        || matches!(input.filename, "." | "..")
        || input.filename.contains(['/', '\\', '\0', ':'])
        || input.bytes <= 0
        || input.sha256.len() != 64
        || !input
            .sha256
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(TransferError::BadInput);
    }
    if input.bytes > FILE_BYTES_MAX {
        return Err(TransferError::TooLarge);
    }
    let mut digest = [0; 32];
    hex::decode_to_slice(input.sha256, &mut digest).map_err(|_| TransferError::BadInput)?;
    Ok(digest)
}

async fn lock_household(conn: &mut PgConnection, household_id: Uuid) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('ownhealth.import.staging:' || $1::uuid::text, 0))")
        .bind(household_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Erase unsubmitted bytes without disturbing an open proposal or a concurrent append.
pub async fn clear_expired(conn: &mut PgConnection, household_id: Option<Uuid>) -> Result<()> {
    sqlx::query(
        "with expired as (
             update import_transfer set metadata = ''::bytea where id in (
                 select id from import_transfer
                 where ($1::uuid is null or household_id = $1)
                       and proposal_id is null and expires_at <= clock_timestamp()
                       and octet_length(metadata) > 0
                 for update skip locked
             ) returning id
         )
         delete from import_transfer_chunk c using expired where c.transfer_id = expired.id",
    )
    .bind(household_id)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn begin(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    access: &TransferAccess,
    input: BeginImport<'_>,
) -> TransferResult<Staging> {
    begin_with_format(conn, blobs, access, input, None).await
}

pub async fn begin_document(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    access: &TransferAccess,
    input: BeginImport<'_>,
    format: DocumentFormat,
) -> TransferResult<Staging> {
    if !access.mcp_formats_only || input.kind != format.kind() || input.timezone.is_some() {
        return Err(TransferError::BadInput);
    }
    if input.kind == ImportKind::Document && !access.permission.has("read:records") {
        return Err(missing_scope().into());
    }
    let max_bytes = match format {
        DocumentFormat::FhirJson | DocumentFormat::FhirNdjson => FHIR_BYTES_MAX,
        DocumentFormat::WearableDailyCsv => daily::MAX_BYTES,
        DocumentFormat::ClinicalArchiveJsonl => {
            access.require_archive_access()?;
            crate::archive::MAX_BYTES as i64
        }
        _ => DOCUMENT_BYTES_MAX,
    };
    if input.bytes > max_bytes {
        return Err(TransferError::TooLarge);
    }
    begin_with_format(conn, blobs, access, input, Some(format)).await
}

async fn begin_with_format(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    access: &TransferAccess,
    input: BeginImport<'_>,
    format: Option<DocumentFormat>,
) -> TransferResult<Staging> {
    access.scope(input.kind)?;
    let digest = declaration(&input)?;
    let profile = &access.permission.profile;
    // One household lock serializes the household and token quota checks.
    lock_household(conn, profile.household_id).await?;
    clear_expired(conn, Some(profile.household_id)).await?;
    let (count, bytes, token_count, token_bytes): (i64, i64, i64, i64) = sqlx::query_as(
        "select count(*), coalesce(sum(t.expected_bytes), 0)::bigint,
                count(*) filter (where t.token_id = $2),
                coalesce(sum(t.expected_bytes) filter (where t.token_id = $2), 0)::bigint
         from import_transfer t left join review_item r on r.id = t.proposal_id
         where t.household_id = $1 and ((t.proposal_id is null and t.expires_at > clock_timestamp()) or r.status = 'open')",
    )
    .bind(profile.household_id)
    .bind(access.token_id)
    .fetch_one(&mut *conn)
    .await?;
    if count >= TRANSFERS_PER_HOUSEHOLD
        || token_count >= TRANSFERS_PER_TOKEN
        || bytes + input.bytes > STAGED_BYTES_PER_HOUSEHOLD
        || token_bytes + input.bytes > STAGED_BYTES_PER_TOKEN
    {
        return Err(TransferError::Quota);
    }
    let id = Uuid::new_v4();
    let metadata = Metadata {
        filename: input.filename.into(),
        timezone: input.timezone.map(str::to_string),
        sha256: digest,
        format,
    };
    let plaintext = serde_json::to_vec(&metadata).map_err(Error::from)?;
    let key = profile_key(blobs, profile.id, true).await?;
    let sealed = key
        .seal_value(&plaintext, associated_data(id, None).as_bytes())
        .map_err(Error::from)?;
    let expires_at = sqlx::query_scalar(
        "insert into import_transfer (id, token_id, household_id, profile_id, kind, metadata,
          expected_bytes, archive_access_required, expires_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, clock_timestamp() + interval '24 hours')
         returning expires_at",
    )
    .bind(id)
    .bind(access.token_id)
    .bind(profile.household_id)
    .bind(profile.id)
    .bind(input.kind.name())
    .bind(sealed)
    .bind(input.bytes)
    .bind(matches!(format, Some(DocumentFormat::ClinicalArchiveJsonl)))
    .fetch_one(&mut *conn)
    .await?;
    audit(conn, access, id, "import_begin", input.kind.name(), None).await?;
    Ok(Staging {
        upload_id: id,
        chunk_bytes_max: CHUNK_BYTES_MAX,
        next_offset: 0,
        expires_at,
    })
}

async fn authorized_transfer(conn: &mut PgConnection, access: &TransferAccess, id: Uuid) -> TransferResult<Transfer> {
    let transfer = sqlx::query_as::<_, Transfer>(
        "select t.*, (t.expires_at <= clock_timestamp()) as expired, r.status as review_status
         from import_transfer t left join review_item r on r.id = t.proposal_id
         where t.id = $1 and t.token_id = $2 and t.profile_id = $3
           and (not $4 or t.kind in ('document', 'wearable_derived_import')) for update of t",
    )
    .bind(id)
    .bind(access.token_id)
    .bind(access.permission.profile.id)
    .bind(access.mcp_formats_only)
    .fetch_optional(conn)
    .await?
    .ok_or(TransferError::Unknown)?;
    let kind = ImportKind::parse(&transfer.kind)?;
    access.scope(kind)?;
    if access.mcp_formats_only && kind == ImportKind::Document && !access.permission.has("read:records") {
        return Err(missing_scope().into());
    }
    if transfer.archive_access_required {
        access.require_archive_access()?;
    }
    Ok(transfer)
}

/// Authorize an append receipt even after its staging bytes were cleared.
pub async fn check_owner(conn: &mut PgConnection, access: &TransferAccess, id: Uuid) -> TransferResult<()> {
    authorized_transfer(conn, access, id).await.map(|_| ())
}

async fn owned(conn: &mut PgConnection, access: &TransferAccess, id: Uuid) -> TransferResult<Transfer> {
    let transfer = authorized_transfer(conn, access, id).await?;
    if transfer.proposal_id.is_none() && transfer.expired {
        return Err(TransferError::Expired);
    }
    Ok(transfer)
}

impl Transfer {
    fn check_staging(&self) -> TransferResult<()> {
        if self.proposal_id.is_none() {
            Ok(())
        } else {
            Err(TransferError::Submitted)
        }
    }

    fn metadata(&self, key: &Dek) -> Result<Metadata> {
        let plaintext = key.open_value(&self.metadata, associated_data(self.id, None).as_bytes())?;
        Ok(serde_json::from_slice(&plaintext)?)
    }

    fn status(&self) -> TransferResult<TransferStatus> {
        Ok(match (self.proposal_id, self.review_status.as_deref()) {
            (None, _) => TransferStatus::Staging {
                next_offset: self.next_offset,
            },
            (Some(proposal_id), Some("open")) => TransferStatus::QueuedForReview { proposal_id },
            (Some(proposal_id), Some("rejected" | "dismissed")) => TransferStatus::Rejected { proposal_id },
            (Some(proposal_id), Some("accepted")) => TransferStatus::Accepted { proposal_id },
            _ => return Err(TransferError::Unknown),
        })
    }
}

pub async fn append(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    access: &TransferAccess,
    id: Uuid,
    offset: i64,
    bytes: &[u8],
) -> TransferResult<Progress> {
    let transfer = owned(conn, access, id).await?;
    transfer.check_staging()?;
    if offset < 0 || bytes.is_empty() {
        return Err(TransferError::BadInput);
    }
    if offset != transfer.next_offset {
        return Err(TransferError::Offset(transfer.next_offset));
    }
    if bytes.len() > CHUNK_BYTES_MAX || bytes.len() as i64 > transfer.expected_bytes - offset {
        return Err(TransferError::TooLarge);
    }
    let key = profile_key(blobs, access.permission.profile.id, false).await?;
    let ciphertext = key
        .seal_value(bytes, associated_data(id, Some(offset)).as_bytes())
        .map_err(Error::from)?;
    sqlx::query("insert into import_transfer_chunk (transfer_id, byte_offset, ciphertext) values ($1, $2, $3)")
        .bind(id)
        .bind(offset)
        .bind(ciphertext)
        .execute(&mut *conn)
        .await?;
    let next_offset = offset + bytes.len() as i64;
    sqlx::query("update import_transfer set next_offset = $2 where id = $1")
        .bind(id)
        .bind(next_offset)
        .execute(&mut *conn)
        .await?;
    audit(conn, access, id, APPENDED, &format!("bytes={}", bytes.len()), None).await?;
    Ok(Progress {
        upload_id: id,
        next_offset,
        complete: next_offset == transfer.expected_bytes,
    })
}

/// Discard an unsubmitted transfer: erase its staged bytes and free its staging slot at once.
/// Cancelling again, or after expiry, is the same success. A submitted transfer stays in review.
pub async fn cancel(conn: &mut PgConnection, access: &TransferAccess, id: Uuid) -> TransferResult<()> {
    let transfer = authorized_transfer(conn, access, id).await?;
    transfer.check_staging()?;
    sqlx::query("delete from import_transfer_chunk where transfer_id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "update import_transfer set metadata = ''::bytea, expires_at = least(expires_at, clock_timestamp()) \
         where id = $1",
    )
    .bind(id)
    .execute(&mut *conn)
    .await?;
    audit(conn, access, id, "import_cancel", &transfer.kind, None).await?;
    Ok(())
}

/// Read the state after checking ownership, scope and staging expiry. The caller writes the audit.
pub async fn inspect(conn: &mut PgConnection, access: &TransferAccess, id: Uuid) -> TransferResult<TransferStatus> {
    owned(conn, access, id).await?.status()
}

pub async fn status(conn: &mut PgConnection, access: &TransferAccess, id: Uuid) -> TransferResult<TransferStatus> {
    let transfer = owned(conn, access, id).await?;
    let status = transfer.status()?;
    audit(conn, access, id, "import_status", &transfer.kind, transfer.proposal_id).await?;
    Ok(status)
}

/// A complete transfer captured while checking access. From this point its declaration and
/// chunks cannot change. Expiry, deletion or a review decision can still remove the chunks.
pub struct CompleteImport {
    transfer: Transfer,
    profile_id: Uuid,
}

pub async fn prepare_queue(
    conn: &mut PgConnection,
    access: &TransferAccess,
    id: Uuid,
) -> TransferResult<CompleteImport> {
    let transfer = owned(conn, access, id).await?;
    transfer.check_staging()?;
    if transfer.next_offset != transfer.expected_bytes {
        return Err(TransferError::Incomplete);
    }
    Ok(CompleteImport {
        transfer,
        profile_id: access.permission.profile.id,
    })
}

/// The result of checking the immutable bytes, safe to pass into a new write transaction.
pub struct VerifiedImport {
    id: Uuid,
    format: &'static str,
    declared_format: bool,
    daily_sensitive: bool,
}

impl CompleteImport {
    pub async fn verify(self, conn: &mut PgConnection, blobs: &BlobStore) -> TransferResult<VerifiedImport> {
        let Self { transfer, profile_id } = self;
        let key = profile_key(blobs, profile_id, false).await?;
        let metadata = transfer.metadata(&key)?;
        let upload = verify(conn, blobs, &transfer, &key, profile_id, &metadata).await?;
        let format = upload.format(&key, profile_id, &metadata).await?;
        if ImportKind::for_format(format) != Some(ImportKind::parse(&transfer.kind)?) {
            return Err(TransferError::Unsupported);
        }
        let daily_sensitive = if format == daily::FORMAT {
            let (_, preview) = upload.daily_bytes(&key, profile_id).await?;
            if !daily::terms_allow(Reader::Shared, &preview.providers) {
                return Err(TransferError::ProviderTerms);
            }
            preview.sensitive
        } else {
            false
        };
        Ok(VerifiedImport {
            id: transfer.id,
            format,
            declared_format: metadata.format.is_some(),
            daily_sensitive,
        })
    }
}

/// Verify the file before creating a proposal. Approval verifies the submitted bytes again,
/// then claims the proposal and confirms the transfer before dispatch.
pub async fn queue(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    access: &TransferAccess,
    id: Uuid,
) -> TransferResult<QueuedImport> {
    let verified = prepare_queue(conn, access, id).await?.verify(conn, blobs).await?;
    queue_verified(conn, access, verified).await
}

/// Recheck the current transfer under lock before publishing the verified result.
pub async fn queue_verified(
    conn: &mut PgConnection,
    access: &TransferAccess,
    verified: VerifiedImport,
) -> TransferResult<QueuedImport> {
    let VerifiedImport {
        id,
        format,
        declared_format,
        daily_sensitive,
    } = verified;
    let CompleteImport { transfer, .. } = prepare_queue(conn, access, id).await?;
    let kind = ImportKind::parse(&transfer.kind)?;
    let profile = &access.permission.profile;
    if format == daily::FORMAT {
        daily::require_import(&access.permission, daily_sensitive)?;
    }
    let category = if format == crate::archive::FORMAT {
        format_scope(format, kind, &access.permission)
    } else if declared_format && format != daily::FORMAT {
        access.permission.has("read:records").then_some("read:records")
    } else {
        format_scope(format, kind, &access.permission)
    }
    .ok_or_else(missing_scope)?;
    // Serialize publication with new reservations. A transfer that expired during sniffing
    // cannot become an open proposal after its reserved size was released.
    lock_household(conn, profile.household_id).await?;
    let expired: bool = sqlx::query_scalar("select expires_at <= clock_timestamp() from import_transfer where id = $1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    if expired {
        return Err(TransferError::Expired);
    }
    let change = McpChange {
        draft: ChangeDraft {
            record_kind: if format == daily::FORMAT {
                daily::KIND
            } else {
                REVIEW_RECORD_KIND
            }
            .into(),
            op: ChangeOp::Add,
            target: None,
            reason: None,
            fields: Some(Map::from_iter([
                ("kind".into(), json!(kind)),
                ("format".into(), json!(format)),
                ("bytes".into(), json!(transfer.expected_bytes)),
            ])),
            based_on: Vec::new(),
        },
        category: category.into(),
        sensitive: daily_sensitive || format == crate::archive::FORMAT,
        manage: false,
        checks: Vec::new(),
        previous_fields: Map::new(),
        next_fields: None,
        required_documents: Vec::new(),
        replaces_note: None,
        unassessed_checks: None,
    };
    let proposal_id = create_item(
        &mut *conn,
        &ReviewItemIn {
            kind: MCP_CHANGE_KIND.into(),
            household_id: Some(profile.household_id),
            profile_id: Some(profile.id),
            proposed_by_token: Some(access.token_id),
            ref_table: Some(REF_TABLE.into()),
            ref_id: Some(id),
            payload: serde_json::to_value(change).map_err(Error::from)?,
            ..ReviewItemIn::default()
        },
    )
    .await?;
    sqlx::query("update import_transfer set proposal_id = $2 where id = $1")
        .bind(id)
        .bind(proposal_id)
        .execute(&mut *conn)
        .await?;
    audit(conn, access, id, "import_submit", kind.name(), Some(proposal_id)).await?;
    Ok(QueuedImport {
        upload_id: id,
        proposal_id,
    })
}

struct SniffFile(PathBuf);

impl Drop for SniffFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(feature = "testing")]
mod filing_pause {
    use std::collections::{HashMap, HashSet};
    use std::sync::{LazyLock, Mutex};

    use tokio::sync::oneshot;
    use uuid::Uuid;

    type Pause = (oneshot::Sender<()>, oneshot::Receiver<()>);
    static PAUSES: LazyLock<Mutex<HashMap<Uuid, Pause>>> = LazyLock::new(Mutex::default);

    pub fn arm(profile: Uuid) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived, arrival) = oneshot::channel();
        let (release, released) = oneshot::channel();
        if let Ok(mut pauses) = PAUSES.lock() {
            pauses.insert(profile, (arrived, released));
        }
        (arrival, release)
    }

    pub(super) async fn wait(profile: Uuid) {
        let pause = PAUSES.lock().ok().and_then(|mut pauses| pauses.remove(&profile));
        if let Some((arrived, released)) = pause {
            let _ = arrived.send(());
            let _ = released.await;
        }
    }

    static FAILS: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(Mutex::default);

    /// Make the next file preparation for `profile` fail with an I/O error after its pause.
    pub fn fail(profile: Uuid) {
        if let Ok(mut fails) = FAILS.lock() {
            fails.insert(profile);
        }
    }

    pub(super) fn failing(profile: Uuid) -> bool {
        FAILS.lock().is_ok_and(|mut fails| fails.remove(&profile))
    }
}

#[cfg(feature = "testing")]
pub use filing_pause::{arm as pause_staged_filing, fail as fail_staged_filing};

struct VerifiedFile {
    path: SniffFile,
    sha: [u8; 32],
    publication: Publication,
    file: tokio::fs::File,
}

impl VerifiedFile {
    async fn format(&self, key: &Arc<Dek>, profile_id: Uuid, metadata: &Metadata) -> TransferResult<&'static str> {
        let (path, key, sha, filename) = (self.path.0.clone(), key.clone(), self.sha, metadata.filename.clone());
        let declared = metadata.format;
        tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(path).map_err(Error::from)?;
            let reader = SealedReader::open(file, &key, profile_id, &sha).map_err(Error::from)?;
            if let Some(format) = declared {
                if !format.matches(&filename, reader)? {
                    return Err(TransferError::Unsupported);
                }
                return Ok(format.name());
            }
            Ok(super::sniff_reader(&filename, reader)?)
        })
        .await
        .map_err(|error| Error::Other(error.into()))?
    }

    async fn daily_bytes(&self, key: &Arc<Dek>, profile_id: Uuid) -> TransferResult<(Vec<u8>, daily::Preview)> {
        let (path, key, sha) = (self.path.0.clone(), key.clone(), self.sha);
        tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(path).map_err(Error::from)?;
            let reader = SealedReader::open(file, &key, profile_id, &sha).map_err(Error::from)?;
            let mut bytes = Vec::new();
            reader
                .take(daily::MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(Error::from)?;
            let preview = daily::parse(&bytes)?;
            Ok((bytes, preview))
        })
        .await
        .map_err(|error| Error::Other(error.into()))?
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Publication {
    profile_id: Uuid,
    sha: String,
    seal: [u8; 32],
    spool: Uuid,
}

impl Publication {
    fn spool_path(blobs: &BlobStore, spool: Uuid) -> Result<PathBuf> {
        Ok(blobs.staging_path(&format!("copy-import-transfer-{spool}"))?)
    }

    // The database and filesystem commit separately. The job survives a lost request or a crash.
    async fn reserve(&self, conn: &mut PgConnection, key: &Dek) -> Result<i64> {
        let sealed = key.seal_value(&serde_json::to_vec(self)?, CLEANUP_JOB.as_bytes())?;
        enqueue(
            conn,
            CLEANUP_JOB,
            &json!({"profile_id": self.profile_id, "sealed": hex::encode(sealed)}),
            EnqueueOptions {
                run_after: Some(Utc::now() + chrono::Duration::minutes(1)),
                ..EnqueueOptions::default()
            },
        )
        .await?
        .ok_or_else(|| Error::Other(anyhow::anyhow!("Could not reserve staged blob cleanup")))
    }

    async fn settle(&self, conn: &mut PgConnection, blobs: &BlobStore) -> Result<bool> {
        let mut tx = conn.begin().await?;
        // the removal claim of the profile's copy: it waits for the copy's writers, and answers at once
        // while a backup copies the files
        let claimed = crate::blobs::claim(
            &mut tx,
            BlobOwner::Profile(self.profile_id),
            &self.sha,
            crate::blobs::ClaimMode::Remove,
        )
        .await?;
        if !matches!(claimed, crate::blobs::Claimed::Remove(_)) {
            return Ok(false);
        }
        if Self::spool_path(blobs, self.spool)?.try_exists()? {
            return Ok(false);
        }
        let mine = holders(&mut tx, Some(self.profile_id), &self.sha).await?.mine;
        self.finish(blobs, mine)?;
        tx.commit().await?;
        Ok(true)
    }

    fn finish(&self, blobs: &BlobStore, keep: bool) -> Result<()> {
        Ok(blobs.settle_reviewed(BlobOwner::Profile(self.profile_id), &self.sha, &self.seal, keep)?)
    }
}

/// Register recovery for an approval that stopped between publishing its file and committing.
pub fn register_cleanup() {
    register_handler(CLEANUP_JOB, |ctx, job| {
        Box::pin(async move {
            let profile_id = job.uuid("profile_id")?;
            let Some(key) = lookup_profile_key(&ctx.blobs, profile_id, false).await? else {
                // The unkeyed blob sweep takes care of deleted profiles.
                return Ok(None);
            };
            let sealed = job
                .str("sealed")
                .and_then(|sealed| hex::decode(sealed).ok())
                .ok_or_else(|| JobError::permanent("Invalid reviewed upload cleanup payload"))?;
            let decoded = key.open_value(&sealed, CLEANUP_JOB.as_bytes()).map_err(Error::from)?;
            let publication: Publication = serde_json::from_slice(&decoded).map_err(Error::from)?;
            let mut conn = ctx.pool.acquire().await?;
            if !publication.settle(&mut conn, &ctx.blobs).await? {
                return Err(JobError {
                    waits: true,
                    ..JobError::retry("A review or backup still holds the upload")
                });
            }
            Ok(None)
        })
    });
}

/// A seekable, encrypted copy keeps the digest pass bounded and lets the dispatcher sniff ZIPs.
async fn verify(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    transfer: &Transfer,
    key: &Dek,
    profile_id: Uuid,
    metadata: &Metadata,
) -> TransferResult<VerifiedFile> {
    let spool = Uuid::new_v4();
    let path = SniffFile(Publication::spool_path(blobs, spool)?);
    let mut file = tokio::fs::File::from_std(create_locked_private(&path.0).map_err(Error::from)?);
    file.write_all(&[0; HEADER]).await.map_err(Error::from)?;
    let mut sealer = Sealer::new(key, Slot::Profile(profile_id).id());
    let mut digest = Sha256::new();
    let mut record = zeroize::Zeroizing::new(Vec::with_capacity(RECORD));
    let mut position = 0;
    let mut chunks = sqlx::query_as::<_, (i64, Vec<u8>)>(
        "select byte_offset, ciphertext from import_transfer_chunk where transfer_id = $1 order by byte_offset",
    )
    .bind(transfer.id)
    .fetch(conn);
    while let Some((offset, ciphertext)) = chunks.try_next().await? {
        if offset != position {
            return Err(TransferError::Incomplete);
        }
        let plaintext = key
            .open_value(&ciphertext, associated_data(transfer.id, Some(offset)).as_bytes())
            .map_err(Error::from)?;
        digest.update(&*plaintext);
        let mut bytes = plaintext.as_slice();
        while !bytes.is_empty() {
            let take = bytes.len().min(RECORD - record.len());
            record.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            position += take as i64;
            if record.len() == RECORD || position == transfer.expected_bytes {
                let sealed = sealer
                    .seal(&record, position == transfer.expected_bytes)
                    .map_err(Error::from)?;
                file.write_all(&sealed).await.map_err(Error::from)?;
                record.clear();
            }
        }
    }
    if position != transfer.expected_bytes {
        return Err(TransferError::Incomplete);
    }
    let sha: [u8; 32] = digest.finalize().into();
    if sha != metadata.sha256 {
        return Err(TransferError::Checksum);
    }
    file.seek(SeekFrom::Start(0)).await.map_err(Error::from)?;
    let header = sealer.header(&sha);
    file.write_all(&header).await.map_err(Error::from)?;
    file.flush().await.map_err(Error::from)?;
    Ok(VerifiedFile {
        path,
        sha,
        publication: Publication {
            profile_id,
            sha: hex::encode(sha),
            seal: Sha256::digest(header).into(),
            spool,
        },
        file,
    })
}

fn format_scope(format: &str, kind: ImportKind, permission: &Permission) -> Option<&'static str> {
    match format {
        crate::archive::FORMAT => permission.may_read_sensitive("read:records").then_some("read:records"),
        "fhir_json" | "fhir_ndjson" | "ccda" if permission.has("read:records") => Some("read:records"),
        "fhir_json" | "fhir_ndjson" | "ccda" => None,
        _ => kind.allowed_scope(permission),
    }
}

fn unavailable() -> Error {
    Error::NotFound("No such review item.".into())
}

async fn approval_permission(
    conn: &mut PgConnection,
    principal: &Principal,
    profile: Uuid,
    denied: fn() -> Error,
    lock: bool,
) -> Result<Permission> {
    let permission = if lock {
        lock_own_permission(conn, principal, profile).await
    } else {
        effective_permission(conn, principal, profile).await
    }
    .map_err(|error| match error {
        Error::AccessDenied { .. } => denied(),
        other => other,
    })?;
    if !permission.has_ordinary_grant {
        return Err(denied());
    }
    Ok(permission.own_only())
}

async fn reviewer_permission(
    conn: &mut PgConnection,
    reviewer: &Principal,
    item: &ReviewItem,
    lock: bool,
) -> Result<Permission> {
    let profile = item.profile_id.ok_or_else(unavailable)?;
    let permission = approval_permission(conn, reviewer, profile, unavailable, lock).await?;
    if reviewer.token_id.is_some()
        || !permission.can("review")
        || !permission.can("import")
        || !shows_mcp_change(item, &permission)
    {
        return Err(unavailable());
    }
    Ok(permission)
}

/// Whether `reviewer` may approve this upload: the check that [`prepare_approval`] starts with, alone.
pub async fn may_approve(conn: &mut PgConnection, reviewer: &Principal, item: &ReviewItem) -> Result<()> {
    reviewer_permission(conn, reviewer, item, false).await.map(|_| ())
}

async fn proposer_permission(
    conn: &mut PgConnection,
    item: &ReviewItem,
    profile: Uuid,
    lock: bool,
) -> Result<Permission> {
    let token = item.proposed_by_token.ok_or_else(approval_conflict)?;
    let proposer = if lock {
        review_mcp_principal(conn, token).await
    } else {
        review_mcp_principal_hint(conn, token).await
    }?
    .ok_or_else(approval_conflict)?;
    let permission = approval_permission(conn, &proposer, profile, approval_conflict, lock).await?;
    if !permission.can("import") || !permission.has("write:propose") || !shows_mcp_change(item, &permission) {
        return Err(approval_conflict());
    }
    Ok(permission)
}

fn approval_conflict() -> Error {
    Error::Review("This upload can no longer be approved with the current permissions.".into())
}

fn verify_error(error: TransferError) -> Error {
    match error {
        TransferError::Core(error) => error,
        _ => Error::Review("The staged upload changed. Send the file again to review it.".into()),
    }
}

async fn approval_transfer(conn: &mut PgConnection, item: &ReviewItem, lock: bool) -> Result<Option<Transfer>> {
    let sql = if lock {
        "select t.*, false as expired, 'open'::text as review_status from import_transfer t
         where t.id = $1 and t.proposal_id = $2 and t.profile_id = $3 and t.token_id = $4 for update of t"
    } else {
        "select t.*, false as expired, 'open'::text as review_status from import_transfer t
         where t.id = $1 and t.proposal_id = $2 and t.profile_id = $3 and t.token_id = $4"
    };
    Ok(sqlx::query_as(sql)
        .bind(item.ref_id)
        .bind(item.id)
        .bind(item.profile_id)
        .bind(item.proposed_by_token)
        .fetch_optional(conn)
        .await?)
}

struct VerifiedTransfer {
    transfer: Transfer,
    key: Arc<Dek>,
    metadata: Metadata,
    upload: VerifiedFile,
    format: UploadKind,
    cleanup_job: i64,
}

fn approval_format<'a>(
    item: &'a ReviewItem,
    transfer: &Transfer,
    reviewer: &Permission,
    proposer: &Permission,
) -> Result<&'a str> {
    let kind = ImportKind::parse(&transfer.kind)?;
    let format = item
        .payload
        .pointer("/draft/fields/format")
        .and_then(Value::as_str)
        .ok_or_else(approval_conflict)?;
    if ImportKind::for_format(format) != Some(kind)
        || format_scope(format, kind, proposer).is_none()
        || format_scope(format, kind, reviewer).is_none()
    {
        return Err(approval_conflict());
    }
    Ok(format)
}

async fn verify_for_approval(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    item: &ReviewItem,
    reviewer: &Permission,
    proposer: &Permission,
) -> Result<VerifiedTransfer> {
    let transfer = approval_transfer(conn, item, false)
        .await?
        .filter(|transfer| !transfer.metadata.is_empty())
        .ok_or_else(approval_conflict)?;
    let format = approval_format(item, &transfer, reviewer, proposer)?;
    let profile_id = reviewer.profile.id;
    let key = profile_key(blobs, profile_id, false).await?;
    let metadata = transfer.metadata(&key)?;
    let upload = verify(conn, blobs, &transfer, &key, profile_id, &metadata)
        .await
        .map_err(verify_error)?;
    // A declared format (an MCP document import) must match the content; otherwise the content decides.
    let sniffed = upload.format(&key, profile_id, &metadata).await.map_err(verify_error)?;
    if sniffed != format {
        return Err(verify_error(TransferError::Unsupported));
    }
    #[cfg(feature = "testing")]
    {
        filing_pause::wait(profile_id).await;
        if filing_pause::failing(profile_id) {
            return Err(std::io::Error::other("injected file preparation failure").into());
        }
    }
    upload.file.sync_all().await?;
    let cleanup_job = upload.publication.reserve(conn, &key).await?;
    Ok(VerifiedTransfer {
        transfer,
        key,
        metadata,
        upload,
        format: sniffed,
        cleanup_job,
    })
}

/// One approval of a proposal verifies its upload at a time. Each verification spools a full copy
/// of the upload, so queued requests wait here instead of spooling their own, and then read the
/// proposal again: once the first approval commits they replay it. The turn is held until the
/// decision is settled and is released when the request ends, also when it is cancelled.
mod verifying {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

    use tokio::sync::{Mutex as Turn, OwnedMutexGuard};
    use uuid::Uuid;

    static TURNS: LazyLock<Mutex<HashMap<Uuid, Weak<Turn<()>>>>> = LazyLock::new(Mutex::default);

    fn turn(proposal: Uuid) -> Arc<Turn<()>> {
        let mut turns = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
        turns.retain(|_, turn| turn.strong_count() > 0);
        if let Some(turn) = turns.get(&proposal).and_then(Weak::upgrade) {
            return turn;
        }
        let turn = Arc::new(Turn::new(()));
        turns.insert(proposal, Arc::downgrade(&turn));
        turn
    }

    pub(super) async fn wait(proposal: Uuid) -> OwnedMutexGuard<()> {
        turn(proposal).lock_owned().await
    }

    /// How many requests wait for the proposal's current verification to end.
    #[cfg(feature = "testing")]
    pub fn waiting(proposal: Uuid) -> usize {
        let turns = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
        turns
            .get(&proposal)
            .map_or(0, |turn| turn.strong_count().saturating_sub(1))
    }
}

#[cfg(feature = "testing")]
pub use verifying::waiting as approvals_waiting_to_verify;

pub struct PreparedApproval {
    item: ReviewItem,
    verified: Result<Option<VerifiedTransfer>>,
    turn: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// Check visibility and verify the submitted bytes on a connection outside the decision transaction.
/// A request that waits for another approval's verification of the same proposal holds no connection
/// while it waits: it checks visibility on one first, gives it back, and takes one again with its turn.
pub async fn prepare_approval(
    pool: &sqlx::PgPool,
    blobs: &BlobStore,
    principal: &Principal,
    item: &ReviewItem,
    edits: Option<&Value>,
) -> Result<PreparedApproval> {
    if item.kind != MCP_CHANGE_KIND || item.ref_table.as_deref() != Some(REF_TABLE) {
        return Err(unavailable());
    }
    let mut conn = pool.acquire().await?;
    let mut reviewer = reviewer_permission(&mut conn, principal, item, false).await?;
    if edits.is_some_and(|edits| edits.as_object().is_none_or(|fields| !fields.is_empty())) {
        return Err(Error::Invalid(
            "A staged upload cannot be edited during approval.".into(),
        ));
    }
    let (turn, item) = if item.status == "open" {
        drop(conn);
        let turn = verifying::wait(item.id).await;
        conn = pool.acquire().await?;
        // Read the proposal and the reviewer's access again: an approval that held the turn may have
        // decided it, and a grant may have changed while this request waited.
        let current = crate::review::get_item(&mut conn, item.id)
            .await?
            .filter(|current| current.kind == MCP_CHANGE_KIND && current.ref_table.as_deref() == Some(REF_TABLE))
            .ok_or_else(unavailable)?;
        if current.status == "open" {
            reviewer = reviewer_permission(&mut conn, principal, &current, false).await?;
        }
        (Some(turn), current)
    } else {
        (None, item.clone())
    };
    let conn = &mut *conn;
    let verified = match item.status.as_str() {
        "accepted" => Ok(None),
        // Any refusal here, the proposer's lost access too, waits for the locked proposal in
        // `approve_locked`: an approval that committed meanwhile makes this request its replay.
        "open" => match proposer_permission(conn, &item, reviewer.profile.id, false).await {
            // A concurrent decision may clear the bytes or delete the profile key.
            Ok(proposer) => verify_for_approval(conn, blobs, &item, &reviewer, &proposer)
                .await
                .map(Some),
            Err(error) => Err(error),
        },
        _ => return Err(Error::Review("This proposal is no longer open.".into())),
    };
    Ok(PreparedApproval { item, verified, turn })
}

/// Apply a prepared import in the browser review transaction. A duplicate stays opaque in the
/// review response, including when the matching document has since moved or become sensitive.
pub async fn approve(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    reviewer: &Principal,
    mut prepared: PreparedApproval,
) -> Result<Vec<Uuid>> {
    // Keep this request's verification turn until its upload is settled, after the decision.
    let _turn = prepared.turn.take();
    let cleanup = prepared
        .verified
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .map(|verified| (verified.cleanup_job, verified.upload.publication.clone()));
    let mut tx = conn.begin().await?;
    let decision = approve_locked(&mut tx, blobs, reviewer, prepared).await;
    let result = match decision {
        Ok(()) => tx.commit().await,
        Err(error) => {
            tx.rollback().await?;
            if let Some((job, publication)) = cleanup {
                settle_after_decision(conn, blobs, job, publication).await;
            }
            return Err(error);
        }
    };
    if let Some((job, publication)) = cleanup {
        settle_after_decision(conn, blobs, job, publication).await;
    }
    result.map(|_| Vec::new()).map_err(Into::into)
}

/// Settle the upload after the decision, however it ended (a commit that landed the file, a rollback, a
/// lost COMMIT response, a replay of an approval that committed meanwhile, a duplicate hidden from a
/// side), under the blob locks, as the cleanup job does. A file this approval landed may since have
/// gone (a FIT worker stores another digest and removes the upload) and another approval may be
/// publishing the same name: the lock keeps this settle from clearing that publication's marker, and the
/// holder check keeps any file a committed row names. While a backup copies or another publication
/// holds the lock, the job settles it later.
async fn settle_after_decision(conn: &mut PgConnection, blobs: &BlobStore, job: i64, publication: Publication) {
    let result = async {
        if publication.settle(conn, blobs).await? {
            sqlx::query("delete from job where id = $1 and state = 'queued'")
                .bind(job)
                .execute(conn)
                .await?;
        }
        Ok::<_, Error>(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(%error, "Reviewed upload cleanup will be retried by its job");
    }
}

/// An original file that becomes visible only with the database decision that names it, the way a
/// reviewed approval publishes its upload. [`StagedOriginal::stage`] seals the bytes for their profile
/// into a private spool and commits the cleanup job first, outside the decision. The decision takes
/// the blob lock ([`StagedOriginal::lock`]), writes its rows and then publishes
/// ([`StagedOriginal::publish`]). After its commit or rollback, [`StagedOriginal::settle`] keeps the file
/// only when a committed row names it; a lost request leaves the job, which settles it the same way.
/// A publication over a file that is already there keeps that file, and one over a missing file of a
/// committed row stores it again.
pub struct StagedOriginal {
    spool: SniffFile,
    file: std::fs::File,
    sha: [u8; 32],
    key: Arc<Dek>,
    publication: Publication,
    job: i64,
}

impl StagedOriginal {
    /// Seal `bytes` for `profile_id` and commit their cleanup job on `conn`, which holds no open
    /// transaction of the decision: a rollback of the decision must not take the job with it.
    pub async fn stage(conn: &mut PgConnection, blobs: &BlobStore, profile_id: Uuid, bytes: &[u8]) -> Result<Self> {
        let key = profile_key(blobs, profile_id, true).await?;
        let spool = Uuid::new_v4();
        let path = Publication::spool_path(blobs, spool)?;
        let staged = SniffFile(path.clone());
        let (sealing, data) = (key.clone(), bytes.to_vec());
        let (file, sha, header) =
            tokio::task::spawn_blocking(move || seal_spool(&path, &sealing, Slot::Profile(profile_id), &data))
                .await
                .map_err(|error| Error::Other(error.into()))??;
        let publication = Publication {
            profile_id,
            sha: hex::encode(sha),
            seal: Sha256::digest(header).into(),
            spool,
        };
        let job = publication.reserve(conn, &key).await?;
        Ok(Self {
            spool: staged,
            file,
            sha,
            key,
            publication,
            job,
        })
    }

    /// The plaintext digest, hex, as a document row stores it.
    pub fn sha256(&self) -> &str {
        &self.publication.sha
    }

    /// Take the profile's blob lock exclusively (and its plain-copy lock shared) in the decision
    /// transaction, in the review lock order: after the profile and before any document. Returns the
    /// write claim for [`StagedOriginal::publish`].
    pub async fn lock(&self, conn: &mut PgConnection) -> Result<Claim> {
        let mut set = crate::lock_set::LockSet::new();
        set.blob(
            self.publication.profile_id,
            &self.publication.sha,
            crate::lock_set::BlobMode::Exclusive,
        );
        let held = set.acquire(conn).await?;
        Claim::of_held(
            &held,
            [(
                BlobOwner::Profile(self.publication.profile_id),
                self.publication.sha.as_str(),
            )],
        )
    }

    /// Publish after every write of the decision, under the claim from [`StagedOriginal::lock`].
    pub fn publish(&self, blobs: &BlobStore, claim: &Claim) -> Result<()> {
        Ok(blobs.land_reviewed(
            claim,
            &self.spool.0,
            Slot::Profile(self.publication.profile_id),
            &self.key,
            &self.sha,
        )?)
    }

    /// Settle after the decision ended, committed or rolled back, on a connection outside it.
    pub async fn settle(self, conn: &mut PgConnection, blobs: &BlobStore) {
        let Self {
            spool,
            file,
            publication,
            job,
            ..
        } = self;
        drop(file);
        drop(spool);
        settle_after_decision(conn, blobs, job, publication).await;
    }
}

/// Seal `bytes` for `slot` into a new locked spool at `path`: the file, the plaintext digest and the
/// header, as [`verify`] writes a reviewed upload.
fn seal_spool(
    path: &std::path::Path,
    key: &Dek,
    slot: Slot,
    bytes: &[u8],
) -> Result<(std::fs::File, [u8; 32], [u8; HEADER])> {
    use std::io::Write;
    let mut file = create_locked_private(path)?;
    file.write_all(&[0; HEADER])?;
    let mut sealer = Sealer::new(key, slot.id());
    let sha: [u8; 32] = Sha256::digest(bytes).into();
    let mut records = bytes.chunks(RECORD).peekable();
    if bytes.is_empty() {
        file.write_all(&sealer.seal(&[], true)?)?;
    }
    while let Some(record) = records.next() {
        file.write_all(&sealer.seal(record, records.peek().is_none())?)?;
    }
    let header = sealer.header(&sha);
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header)?;
    file.sync_all()?;
    Ok((file, sha, header))
}

/// Decide the approval under its locks.
async fn approve_locked(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    reviewer: &Principal,
    prepared: PreparedApproval,
) -> Result<()> {
    use crate::review::mark_mcp_change_accepted;
    use crate::review_locks::{
        lock_mcp_change_after_dependencies, lock_mcp_import_after_dependencies, lock_upload_duplicate,
    };

    let PreparedApproval { item, verified, .. } = prepared;
    let profile_id = item.profile_id.ok_or_else(unavailable)?;
    let user_id = reviewer.user_id.ok_or_else(unavailable)?;
    if !lock_profile_for_share(conn, profile_id).await? {
        return Err(unavailable());
    }
    let reviewer_permission = reviewer_permission(conn, reviewer, &item, true).await?;
    let proposal_id = item.id;
    let event = |action| {
        let mut event = AuditEvent::new("user", "ui", action);
        event.actor_id = Some(user_id);
        event.token_id = item.proposed_by_token;
        event.profile_id = Some(profile_id);
        event.resource_type = Some("proposal".into());
        event.resource_ids = Some(vec![proposal_id.to_string()]);
        event
    };
    let verified = match verified {
        Ok(None) => {
            lock_mcp_change_after_dependencies(conn, &item).await?;
            write_audit(conn, &event("mcp_change_accept_replay")).await?;
            return Ok(());
        }
        Ok(Some(verified)) => Ok(verified),
        Err(error) => Err(error),
    };
    // A conflict here waits for the locked proposal: an approval that committed meanwhile makes this
    // request a replay, which needs no proposer permission. Only filing the upload needs it.
    let proposer_permission = match proposer_permission(conn, &item, profile_id, true).await {
        Ok(permission) => Ok(permission),
        Err(error @ Error::Review(_)) => Err(error),
        Err(error) => return Err(error),
    };
    // Lock the blob and any duplicate before the proposal. Rejection locks the proposal
    // before its trigger clears the transfer, so the transfer row must come last.
    let prepared = match (verified, proposer_permission) {
        (Ok(verified), Ok(proposer)) => {
            // A daily CSV is read and checked here, and takes its series turn before the blob lock, as a
            // direct import of the same series does.
            let daily_csv = if verified.format == daily::FORMAT {
                match verified.upload.daily_bytes(&verified.key, profile_id).await {
                    Ok((bytes, preview)) if daily::terms_allow(Reader::Shared, &preview.providers) => {
                        daily::require_import(&proposer, preview.sensitive).map(|()| Some((bytes, preview)))
                    }
                    Ok(_) => Err(approval_conflict()),
                    Err(error) => Err(verify_error(error)),
                }
            } else {
                Ok(None)
            };
            match daily_csv {
                Ok(daily_csv) => {
                    if let Some((_, preview)) = &daily_csv {
                        daily::lock_import(conn, profile_id, &preview.source).await?;
                    }
                    let sha = verified.upload.publication.sha.clone();
                    let (existing, claim) = lock_upload_duplicate(conn, profile_id, &verified.upload.sha, &sha).await?;
                    Ok((verified, proposer, sha, existing, claim, daily_csv))
                }
                Err(error) => Err(error),
            }
        }
        // Any verification error, an I/O error too, waits for the proposal's status: an approval that
        // committed meanwhile settled the upload, and this request is its replay.
        (Err(error), _) | (Ok(_), Err(error)) => Err(error),
    };
    let item = lock_mcp_import_after_dependencies(conn, &item).await?;
    // A concurrent acceptance may already have cleared the transfer or its chunks.
    if item.status == "accepted" {
        write_audit(conn, &event("mcp_change_accept_replay")).await?;
        return Ok(());
    }
    let (verified, proposer_permission, sha, existing, claim, daily_csv) = prepared?;
    let VerifiedTransfer {
        transfer,
        key,
        metadata,
        upload,
        format,
        ..
    } = verified;
    if approval_transfer(conn, &item, true).await?.as_ref() != Some(&transfer) {
        return Err(approval_conflict());
    }
    approval_format(&item, &transfer, &reviewer_permission, &proposer_permission)?;
    let visible = match existing {
        Some(id) => {
            file_opens(conn, &proposer_permission, id).await? && file_opens(conn, &reviewer_permission, id).await?
        }
        None => true,
    };
    let (document_id, job_id) = if let Some((bytes, preview)) = daily_csv {
        if !visible {
            return Err(approval_conflict());
        }
        // A daily CSV becomes a derived series: its own document and rows, filed from the verified bytes.
        let saved = daily::save(conn, &reviewer_permission, &metadata.filename, &bytes, &preview).await?;
        let document_id: Uuid = sqlx::query_scalar("select document_id from wearable_derivation where id = $1")
            .bind(saved)
            .fetch_one(&mut *conn)
            .await?;
        (Some(document_id), None)
    } else if visible {
        let stored = StoredFile {
            filename: metadata.filename,
            sha256: sha,
            size: transfer.expected_bytes,
        };
        let dispatched = dispatch_classified_uploads(
            conn,
            reviewer_permission.profile.household_id,
            profile_id,
            &[(&stored, format)],
            metadata.timezone.as_deref(),
            IntakePolicy::Reviewed { existing },
        )
        .await
        .map_err(|error| match error {
            Error::Upload(_) => verify_error(TransferError::Unsupported),
            other => other,
        })?;
        let document_id = dispatched
            .pointer("/items/0/document_id")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok());
        let job_id = dispatched.pointer("/items/0/job_id").and_then(Value::as_i64);
        (document_id, job_id)
    } else {
        (None, None)
    };
    sqlx::query("delete from import_transfer_chunk where transfer_id = $1")
        .bind(transfer.id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("update import_transfer set metadata = ''::bytea, document_id = $2, job_id = $3 where id = $1")
        .bind(transfer.id)
        .bind(document_id)
        .bind(job_id)
        .execute(&mut *conn)
        .await?;
    mark_mcp_change_accepted(conn, &item, user_id, &[]).await?;
    write_audit(conn, &event("mcp_change_accept")).await?;
    let mut applied = event(APPLIED);
    applied.resource_type = Some(REF_TABLE.into());
    applied.resource_ids = Some(
        [transfer.id.to_string(), proposal_id.to_string()]
            .into_iter()
            .chain(document_id.map(|id| id.to_string()))
            .chain(job_id.map(|id| id.to_string()))
            .collect(),
    );
    write_audit(conn, &applied).await?;
    if visible {
        // Publish only after every decision write, a daily CSV's original too. The job for this exact
        // spool is already durable.
        blobs.land_reviewed(&claim, &upload.path.0, Slot::Profile(profile_id), &key, &upload.sha)?;
    }
    Ok(())
}

async fn audit(
    conn: &mut PgConnection,
    access: &TransferAccess,
    id: Uuid,
    action: &str,
    summary: &str,
    proposal_id: Option<Uuid>,
) -> Result<()> {
    let mut event = AuditEvent::new("token", "mcp", action);
    event.actor_id = access.principal.user_id;
    event.token_id = Some(access.token_id);
    event.profile_id = Some(access.permission.profile.id);
    event.resource_type = Some(REF_TABLE.into());
    event.resource_ids = Some(
        std::iter::once(id)
            .chain(proposal_id)
            .map(|id| id.to_string())
            .collect(),
    );
    event.args_summary = Some(summary.into());
    write_audit(conn, &event).await?;
    Ok(())
}

/// Take the document and the job out of a log entry about an accepted upload, for every reader (#635). An upload that
/// repeats a file the proposer or the reviewer may not see gets neither, so the number of ids would tell which one it
/// was. The upload and the proposal stay. The stored entry keeps every id: the log cannot change.
pub fn without_landed_ids<T>(action: Option<&str>, resource_type: Option<&str>, ids: &mut Vec<T>) {
    if action == Some(APPLIED) && resource_type == Some(REF_TABLE) {
        ids.truncate(2);
    }
}

/// Whether a log entry says how many bytes a part of an upload had. The parts add up to the size of a file that the
/// reader may not be able to open, so no view of the log shows it (#599). The stored entry keeps it.
pub fn logs_a_size(action: Option<&str>, resource_type: Option<&str>) -> bool {
    action == Some(APPENDED) && resource_type == Some(REF_TABLE)
}

/// Whether a review item is an upload that a person accepted. Its draft holds the size of the file, which no reader
/// sees any more (#599): an upload that repeats a file the proposer may not see becomes no document, so a size that
/// showed only for some of them would tell which. The document details show it to who may open the file.
pub fn is_accepted_upload(status: &str, ref_table: Option<&str>) -> bool {
    status == "accepted" && ref_table == Some(REF_TABLE)
}

/// Take the size of the file out of an item's payload. The stored draft keeps it.
pub fn without_size(payload: &mut Value) {
    if let Some(bytes) = payload.pointer_mut("/draft/fields/bytes") {
        *bytes = Value::Null;
    }
}

pub struct ReviewTransfer {
    pub proposal_id: Uuid,
    pub kind: ImportKind,
    pub bytes: i64,
    pub filename: String,
    pub token_label: Option<String>,
    pub daily: Option<daily::Preview>,
}

/// The browser can inspect an open proposal from its own grant. Unknown and hidden proposals have
/// the same response, and the proposal payload itself contains no filename or upload bytes.
pub async fn review_details(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    reviewer: &Principal,
    proposal_id: Uuid,
) -> Result<Option<ReviewTransfer>> {
    let Some(item) = crate::review::get_item(conn, proposal_id).await? else {
        return Ok(None);
    };
    let Some(profile_id) = item.profile_id else {
        return Ok(None);
    };
    if item.ref_table.as_deref() != Some(REF_TABLE) || item.status != "open" {
        return Ok(None);
    }
    let permission = match lock_own_permission(conn, reviewer, profile_id).await {
        Ok(permission) => permission,
        Err(Error::AccessDenied { .. }) => return Ok(None),
        Err(error) => return Err(error),
    };
    if !permission.can("review") || !crate::review::shows_mcp_change(&item, &permission) {
        return Ok(None);
    }
    let transfer = sqlx::query_as::<_, Transfer>(
        "select t.*, false as expired, 'open'::text as review_status
         from import_transfer t join review_item r on r.id = t.proposal_id
         where t.proposal_id = $1 and t.profile_id = $2 and r.status = 'open' for share of r",
    )
    .bind(proposal_id)
    .bind(profile_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(transfer) = transfer else {
        return Ok(None);
    };
    let key = profile_key(blobs, profile_id, false).await?;
    let metadata = transfer.metadata(&key)?;
    let kind = ImportKind::parse(&transfer.kind)?;
    let daily = if kind == ImportKind::WearableDerivedImport {
        let upload = verify(conn, blobs, &transfer, &key, profile_id, &metadata)
            .await
            .map_err(verify_error)?;
        let (_, ready) = upload.daily_bytes(&key, profile_id).await.map_err(verify_error)?;
        if !daily::may_read(&permission, ready.sensitive) {
            return Ok(None);
        }
        Some(ready)
    } else {
        None
    };
    let token_label = sqlx::query_scalar("select label from api_token where id = $1")
        .bind(item.proposed_by_token)
        .fetch_optional(&mut *conn)
        .await?;
    let mut event = AuditEvent::new(reviewer.actor_kind(), "ui", "import_review_details");
    event.actor_id = reviewer.user_id;
    event.profile_id = Some(profile_id);
    event.resource_type = Some("proposal".into());
    event.resource_ids = Some(vec![proposal_id.to_string()]);
    write_audit(conn, &event).await?;
    Ok(Some(ReviewTransfer {
        proposal_id,
        kind,
        bytes: transfer.expected_bytes,
        filename: metadata.filename,
        token_label,
        daily,
    }))
}

#[cfg(test)]
mod format_tests {
    use super::DocumentFormat::{FhirJson, FhirNdjson, Image};
    use super::{APPLIED, FHIR_BYTES_MAX, REF_TABLE, without_landed_ids};
    use std::io::{Cursor, Seek, Write};

    #[test]
    fn only_the_entry_of_an_accepted_upload_loses_its_document_and_job() {
        let shown = |action: Option<&str>, about: Option<&str>, n: usize| {
            let mut ids: Vec<usize> = (0..n).collect();
            without_landed_ids(action, about, &mut ids);
            ids
        };
        for n in [2, 3, 4] {
            assert_eq!(shown(Some(APPLIED), Some(REF_TABLE), n), [0, 1]);
        }
        for (action, about) in [
            (Some(APPLIED), Some("record")),
            (Some("mcp_change_accept"), Some(REF_TABLE)),
            (Some(APPLIED), None),
            (None, Some(REF_TABLE)),
        ] {
            assert_eq!(shown(action, about, 4), [0, 1, 2, 3], "{action:?} {about:?}");
        }
    }

    #[test]
    #[ignore = "run in isolation to measure peak memory on a 64 MiB file"]
    fn declared_fhir_matches_max_size_array() -> anyhow::Result<()> {
        let mut file = tempfile::tempfile()?;
        let head = b"{\"entry\":[";
        let tail = b"null],\"resourceType\":\"Bundle\"}";
        let block = b"null,".repeat(1024);
        let remaining = FHIR_BYTES_MAX as usize - head.len() - tail.len();
        file.write_all(head)?;
        for _ in 0..remaining / block.len() {
            file.write_all(&block)?;
        }
        file.write_all(&vec![b' '; remaining % block.len()])?;
        file.write_all(tail)?;
        file.rewind()?;
        assert!(FhirJson.matches("synthetic.json", &mut file)?);
        file.rewind()?;
        assert!(FhirNdjson.matches("synthetic.ndjson", &mut file)?);
        Ok(())
    }

    #[test]
    fn declared_fhir_json_accepts_a_late_resource_type() -> anyhow::Result<()> {
        let bundle = format!(
            r#"{{"id":"synthetic","text":"{}","resourceType":"Bundle"}}"#,
            "x".repeat(5000)
        );
        assert!(FhirJson.matches("synthetic.json", Cursor::new(bundle))?);
        Ok(())
    }

    #[test]
    fn declared_fhir_ndjson_rejects_an_array_line() -> anyhow::Result<()> {
        let input = b"{\"resourceType\":\"Patient\"}\n[\"Patient\"]\n";
        assert!(!FhirNdjson.matches("synthetic.ndjson", Cursor::new(input))?);
        Ok(())
    }

    #[test]
    fn document_formats_match_both_declaration_and_content() -> anyhow::Result<()> {
        let png = b"\x89PNG\r\n\x1a\n";
        let bundle = br#"{"resourceType":"Bundle"}"#;
        let cases = [
            (Image, "report.png", png.as_slice(), true),
            (Image, "report.jpg", png.as_slice(), false),
            (Image, "report.png", b"\x89PNGnot-the-full-signature", false),
            (FhirJson, "report.json", bundle.as_slice(), true),
            (FhirJson, "report.json", br#"{"resourceType":"Bundle""#, false),
            (FhirJson, "report.json", br#"{"resourceType":"Bundle9"}"#, false),
            (
                FhirNdjson,
                "report.ndjson",
                b"{\"resourceType\":\"Bundle\"}\n\n{\"resourceType\":\"Patient\"}\n",
                true,
            ),
            (
                FhirNdjson,
                "report.ndjson",
                b"{\"resourceType\":\"Bundle\"}\n{\"resourceType\":",
                false,
            ),
            (FhirNdjson, "report.ndjson", b"", false),
            (
                FhirNdjson,
                "report.ndjson",
                b"{\"resourceType\":\"Patient\"}\r\n\r{\"resourceType\":\"Observation\"}\n",
                true,
            ),
            (
                FhirJson,
                "report.json",
                br#"{"schema":"ownhealth.genome-facts/1","resourceType":"Bundle"}"#,
                false,
            ),
        ];
        for (format, filename, bytes, expected) in cases {
            assert_eq!(
                format.matches(filename, Cursor::new(bytes))?,
                expected,
                "{} with {bytes:?}",
                format.name()
            );
        }
        Ok(())
    }
}
