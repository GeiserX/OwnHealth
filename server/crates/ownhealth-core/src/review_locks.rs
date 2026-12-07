//! Lock order for document, review and imaging mutations.
//!
//! | Order | Lock |
//! | --- | --- |
//! | 0 | Orthanc study advisory lock by StudyInstanceUID, first on paths that take it |
//! | 1 | Profiles in ascending UUID order, in the strongest mode needed |
//! | 2 | Export advisory locks, when needed, before the document |
//! | 3 | Document rows. Uploads take the blob advisory lock before looking up a duplicate |
//! | 4 | Imaging zip advisory lock, then its `imaging_import` row, or the `candidate_row` |
//! | 5 | Dependent rows for the operation: `genome_dataset`, `source`, or `imaging_study` |
//! | 6 | Review items, then the staged transfer if the decision changes one |
//!
//! A move that locks grants takes them before locking the document.
//! Profile deletion locks the profile exclusively before any dependent rows. Its FK-driven
//! deletion passes can then visit those tables in a different order. Call these helpers inside
//! the transaction that does the work. When an unlocked hint becomes stale, roll back the
//! savepoint before trying another set of locks. A caller that already holds some locks must
//! enter at the corresponding step and keep them through the mutation.

use std::collections::BTreeSet;

use chrono::NaiveDate;
use serde_json::Value;
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::access::{lock_profile_for_key_share, lock_profile_for_share, lock_profile_for_update};
use crate::blobs::BlobOwner;
use crate::documents::{RETRACTED_WITH_DOCUMENT, lock_blob, lock_exports};
use crate::review::{MCP_CHANGE_KIND, ReviewItem, family_approval_profile, get_item, identity_destination};
use crate::{Error, Result};

pub const MAX_REASSIGN_RETRIES: usize = 3;
pub const SOURCE_CHANGED: &str = "the review item's source changed repeatedly during the decision";

/// Profile deletion must fence off every decision before following its foreign keys.
pub(crate) async fn lock_profile_for_delete(conn: &mut PgConnection, id: Uuid) -> Result<bool> {
    Ok(
        sqlx::query_scalar::<_, Uuid>("select id from profile where id = $1 for update")
            .bind(id)
            .fetch_optional(conn)
            .await?
            .is_some(),
    )
}

#[derive(Clone, Copy)]
enum DocumentLock {
    KeyShare,
    Share,
    Update,
}

/// Owner hint. The outer option distinguishes a missing document from a household document.
async fn document_owner(conn: &mut PgConnection, id: Uuid) -> Result<Option<Option<Uuid>>> {
    Ok(sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(id)
        .fetch_optional(conn)
        .await?)
}

async fn lock_document_row(conn: &mut PgConnection, id: Uuid, mode: DocumentLock) -> Result<Option<Option<Uuid>>> {
    let sql = match mode {
        DocumentLock::KeyShare => "select profile_id from document where id = $1 for key share",
        DocumentLock::Share => "select profile_id from document where id = $1 for share",
        DocumentLock::Update => "select profile_id from document where id = $1 for update",
    };
    Ok(sqlx::query_scalar(sql).bind(id).fetch_optional(conn).await?)
}

/// Lock an assigned document together with its current profile, retrying a move.
pub async fn lock_assigned_document(conn: &mut PgConnection, id: Uuid) -> Result<Option<Uuid>> {
    for _ in 0..MAX_REASSIGN_RETRIES {
        let Some(owner) = document_owner(conn, id).await?.flatten() else {
            return Ok(None);
        };
        let mut attempt = conn.begin().await?;
        if lock_profile_for_share(&mut attempt, owner).await? {
            match lock_document_row(&mut attempt, id, DocumentLock::Share).await? {
                Some(Some(locked)) if locked == owner => {
                    attempt.commit().await?;
                    return Ok(Some(owner));
                }
                None | Some(None) => {
                    attempt.rollback().await?;
                    return Ok(None);
                }
                _ => {}
            }
        }
        attempt.rollback().await?;
    }
    Err(Error::Lifecycle(format!(
        "document {id} was reassigned repeatedly during bulk approval"
    )))
}

/// With the requested profile already locked, stabilize a document selected for that profile.
/// Release the document lock if the owner changed.
pub async fn lock_document_for_profile(conn: &mut PgConnection, id: Uuid, profile: Uuid) -> Result<bool> {
    let mut attempt = conn.begin().await?;
    let matched = lock_document_row(&mut attempt, id, DocumentLock::Share).await? == Some(Some(profile));
    if matched {
        attempt.commit().await?;
    } else {
        attempt.rollback().await?;
    }
    Ok(matched)
}

#[derive(PartialEq, sqlx::FromRow)]
struct ExportDocument {
    profile_id: Option<Uuid>,
    export_kind: Option<String>,
    mime: String,
    shc: bool,
    genomics: bool,
}

async fn export_document(conn: &mut PgConnection, id: Uuid) -> Result<Option<ExportDocument>> {
    Ok(sqlx::query_as(
        "select profile_id, case when flags ? 'cgm_csv' then 'cgm_csv' when flags ? 'garmin' then 'garmin' \
         when flags ? 'strava' then 'strava' when flags ? 'fitbit_takeout' then 'fitbit_takeout' end as export_kind,
         mime, flags ? 'shc' as shc, coalesce(doc_type = 'genomics', false) as genomics from document where id = $1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?)
}

/// Apple Health ZIPs and SMART Health Cards can include FHIR clinical resources.
pub fn imports_family_members(mime: &str, shc: bool) -> bool {
    shc || matches!(
        mime,
        "application/fhir+json" | "application/fhir+ndjson" | "application/zip"
    )
}

/// Family retractions can change members; ClinVar handover can reference another document
/// on this profile. Serialize these with other changes before touching any document.
pub fn document_change_needs_profile_write(mime: &str, shc: bool, doc_type: Option<&str>) -> bool {
    doc_type == Some("genomics") || imports_family_members(mime, shc)
}

impl ExportDocument {
    fn needs_profile_write(&self) -> bool {
        self.genomics || imports_family_members(&self.mime, self.shc)
    }
}

async fn lock_export_document(conn: &mut PgConnection, id: Uuid, hint: Option<&ExportDocument>) -> Result<bool> {
    if let Some(hint) = hint
        && let (Some(owner), Some(kind)) = (hint.profile_id, &hint.export_kind)
    {
        lock_exports(conn, owner, kind).await?;
    }
    let locked = lock_document_row(conn, id, DocumentLock::Update).await?;
    Ok(locked == hint.map(|row| row.profile_id) && export_document(conn, id).await?.as_ref() == hint)
}

/// After locking the profiles and grants, take the export advisory lock and the document row.
/// A false result requires the caller to roll back its savepoint before retrying.
pub async fn try_lock_export_document(
    conn: &mut PgConnection,
    id: Uuid,
    owner: Option<Uuid>,
    needs_profile_write: bool,
) -> Result<bool> {
    let hint = export_document(conn, id).await?;
    if hint.as_ref().and_then(|row| row.profile_id) != owner
        || hint.as_ref().is_some_and(ExportDocument::needs_profile_write) != needs_profile_write
    {
        return Ok(false);
    }
    lock_export_document(conn, id, hint.as_ref()).await
}

/// Lock the owner and any destination before changing a document.
pub async fn lock_document_for_change(conn: &mut PgConnection, id: Uuid, destination: Option<Uuid>) -> Result<()> {
    lock_document_change(conn, id, destination, false).await.map(|_| ())
}

/// Keep the file owner stable through recording OCR layers and importing their rows.
pub async fn lock_files_owner(conn: &mut PgConnection, id: Uuid) -> Result<Option<BlobOwner>> {
    Ok(lock_document_change(conn, id, None, false)
        .await?
        .map(|owner| BlobOwner::of_document(owner, id)))
}

/// With the document locked, lock its open `pending_document` item and return the item's payload as
/// it is now, or None when the document or the item no longer waits for OCR. A PDF or OCR import adds
/// pages to the same open item under this row lock (`ingest_pdf::add_pending_pages`).
pub async fn lock_pending_pages(conn: &mut PgConnection, document: Uuid, item: Uuid) -> Result<Option<Value>> {
    Ok(sqlx::query_scalar(
        "select r.payload from document d join review_item r on r.document_id = d.id
         where d.id = $1 and r.id = $2 and d.status = 'active'
         and d.ocr_state in ('off', 'not_needed') and r.status = 'open' for update of r",
    )
    .bind(document)
    .bind(item)
    .fetch_optional(conn)
    .await?)
}

/// Retraction can also change studies that still link to the report after it moved profiles.
pub async fn lock_document_for_retraction(conn: &mut PgConnection, id: Uuid) -> Result<()> {
    lock_document_change(conn, id, None, true).await.map(|_| ())
}

async fn lock_document_change(
    conn: &mut PgConnection,
    id: Uuid,
    destination: Option<Uuid>,
    with_studies: bool,
) -> Result<Option<Option<Uuid>>> {
    for _ in 0..MAX_REASSIGN_RETRIES {
        let hint = export_document(conn, id).await?;
        let owner = hint.as_ref().and_then(|row| row.profile_id);
        let write = hint
            .as_ref()
            .filter(|row| row.needs_profile_write())
            .and_then(|row| row.profile_id);
        let mut profiles = if with_studies {
            linked_study_profiles(conn, id).await?
        } else {
            BTreeSet::new()
        };
        profiles.extend([owner, destination].into_iter().flatten());
        let mut attempt = conn.begin().await?;
        let mut locked = BTreeSet::new();
        for profile in profiles {
            if lock_profile(&mut attempt, profile, write).await? {
                locked.insert(profile);
            }
        }
        if owner.is_none_or(|owner| locked.contains(&owner))
            && lock_export_document(&mut attempt, id, hint.as_ref()).await?
            && (!with_studies || linked_study_profiles(&mut attempt, id).await?.is_subset(&locked))
        {
            attempt.commit().await?;
            return Ok(hint.map(|row| row.profile_id));
        }
        attempt.rollback().await?;
    }
    Err(Error::Lifecycle(format!(
        "document {id} changed repeatedly while locking its export"
    )))
}

fn sorted_profiles<const N: usize>(ids: [Option<Uuid>; N]) -> Vec<Uuid> {
    let mut profiles: Vec<Uuid> = ids.into_iter().flatten().collect();
    profiles.sort_unstable();
    profiles.dedup();
    profiles
}

async fn lock_profile(conn: &mut PgConnection, id: Uuid, write: Option<Uuid>) -> Result<bool> {
    if Some(id) == write {
        lock_profile_for_update(conn, id).await
    } else {
        lock_profile_for_share(conn, id).await
    }
}

#[derive(PartialEq, Eq, sqlx::FromRow)]
struct ImagingImport {
    profile_id: Uuid,
    sha: String,
}

pub struct LockedImagingImport {
    id: Uuid,
    pub profile_id: Uuid,
    pub sha: String,
}

impl LockedImagingImport {
    /// The removal can now lock the import's open items in the same order as a decision.
    pub async fn lock_open_items(&self, conn: &mut PgConnection) -> Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(
            "select id from review_item where kind = 'imaging_study' and status = 'open' and ref_table = 'imaging_import'
             and ref_id = $1 order by id for update",
        )
        .bind(self.id)
        .fetch_all(conn)
        .await?)
    }
}

async fn imaging_import(conn: &mut PgConnection, id: Uuid) -> Result<Option<ImagingImport>> {
    Ok(
        sqlx::query_as("select profile_id, encode(zip_blob, 'hex') as sha from imaging_import where id = $1")
            .bind(id)
            .fetch_optional(conn)
            .await?,
    )
}

async fn lock_imaging_row(conn: &mut PgConnection, id: Uuid, row: &ImagingImport) -> Result<bool> {
    lock_blob(conn, row.profile_id, &row.sha, false).await?;
    let current: Option<ImagingImport> = sqlx::query_as(
        "select profile_id, encode(zip_blob, 'hex') as sha from imaging_import where id = $1 for update",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(current.as_ref() == Some(row))
}

/// Lock an upload before accepting, settling or removing its held studies.
pub async fn lock_imaging_import(conn: &mut PgConnection, id: Uuid) -> Result<Option<LockedImagingImport>> {
    let Some(row) = imaging_import(conn, id).await? else {
        return Ok(None);
    };
    let mut attempt = conn.begin().await?;
    if lock_profile_for_share(&mut attempt, row.profile_id).await? && lock_imaging_row(&mut attempt, id, &row).await? {
        attempt.commit().await?;
        return Ok(Some(LockedImagingImport {
            id,
            profile_id: row.profile_id,
            sha: row.sha,
        }));
    }
    attempt.rollback().await?;
    Ok(None)
}

/// Keep the upload and profile alive during Orthanc I/O while allowing non-key profile updates.
pub async fn lock_imaging_import_for_job(conn: &mut PgConnection, id: Uuid, profile: Uuid) -> Result<bool> {
    if !lock_profile_for_key_share(conn, profile).await? {
        return Ok(false);
    }
    Ok(
        sqlx::query_scalar::<_, Uuid>("select id from imaging_import where id = $1 and profile_id = $2 for key share")
            .bind(id)
            .bind(profile)
            .fetch_optional(conn)
            .await?
            .is_some(),
    )
}

/// Once the profile and the refreshed source are locked, serialize updates to the open duplicate.
pub async fn lock_open_agent_proposal(
    conn: &mut PgConnection,
    token: Option<Uuid>,
    hash: &str,
    profile: Uuid,
) -> Result<Option<(Uuid, Option<Uuid>, Option<Value>)>> {
    Ok(sqlx::query_as(
        "select id, document_id, payload->'rows' from review_item
         where kind = 'agent_proposal' and proposed_by_token = $1
         and payload->>'payload_hash' = $2 and profile_id = $3 and status = 'open' limit 1 for update",
    )
    .bind(token)
    .bind(hash)
    .bind(profile)
    .fetch_optional(conn)
    .await?)
}

#[derive(Clone, Copy)]
pub enum Decision<'a> {
    Change,
    Accept(Option<&'a Value>),
}

fn upload_id(item: &ReviewItem) -> Option<Uuid> {
    (item.kind == "imaging_study" && item.ref_table.as_deref() == Some("imaging_import"))
        .then_some(item.ref_id)
        .flatten()
}

fn decision_profiles(item: &ReviewItem, decision: Decision<'_>) -> (Option<Uuid>, Option<Uuid>) {
    match decision {
        Decision::Accept(edits) if item.kind == "document_identity" => {
            (None, identity_destination(item, edits).ok().flatten())
        }
        Decision::Accept(_) => (family_approval_profile(item), None),
        Decision::Change => (None, None),
    }
}

/// Lock a review item and the dependencies a decision might touch. The initial item may have
/// been read to check authorization. Callers must recheck permission against the returned row.
pub async fn lock_review_item(
    conn: &mut PgConnection,
    mut hint: ReviewItem,
    decision: Decision<'_>,
) -> Result<Option<ReviewItem>> {
    let moving = hint.kind == "document_identity" && matches!(decision, Decision::Accept(_));
    for _ in 0..MAX_REASSIGN_RETRIES {
        let (family, destination) = decision_profiles(&hint, decision);
        let mut attempt = conn.begin().await?;
        let mut doc_owner = None;
        let mut export = None;
        if let Some(document) = hint.document_id {
            if moving {
                export = export_document(&mut attempt, document).await?;
                doc_owner = export.as_ref().map(|row| row.profile_id);
            } else {
                doc_owner = document_owner(&mut attempt, document).await?;
            }
        }
        let upload = match upload_id(&hint) {
            Some(id) => imaging_import(&mut attempt, id).await?.map(|row| (id, row)),
            None => None,
        };
        let source = doc_owner.flatten();
        let uploader = upload.as_ref().map(|(_, row)| row.profile_id);
        let write = export
            .as_ref()
            .filter(|row| row.needs_profile_write())
            .and_then(|row| row.profile_id)
            .or(family);
        let mut source_exists = true;
        for profile in sorted_profiles([hint.profile_id, source, uploader, write, destination]) {
            let exists = lock_profile(&mut attempt, profile, write).await?;
            if !exists && (Some(profile) == hint.profile_id || Some(profile) == family) {
                attempt.rollback().await?;
                return Ok(None);
            }
            if !exists && (Some(profile) == source || Some(profile) == uploader) {
                source_exists = false;
                break;
            }
        }
        if !source_exists {
            attempt.rollback().await?;
            continue;
        }
        if let Some(document) = hint.document_id {
            let matched = if moving {
                lock_export_document(&mut attempt, document, export.as_ref()).await?
            } else {
                lock_document_row(&mut attempt, document, DocumentLock::KeyShare).await? == doc_owner
            };
            if !matched {
                attempt.rollback().await?;
                continue;
            }
        }
        if let Some((id, row)) = upload
            && !lock_imaging_row(&mut attempt, id, &row).await?
        {
            attempt.rollback().await?;
            continue;
        }
        if let Some(candidate) = hint.candidate_row_id {
            sqlx::query("select id from candidate_row where id = $1 for update")
                .bind(candidate)
                .execute(&mut *attempt)
                .await?;
        }
        let locked: Option<ReviewItem> = sqlx::query_as("select * from review_item where id = $1 for update")
            .bind(hint.id)
            .fetch_optional(&mut *attempt)
            .await?;
        let Some(locked) = locked.filter(|item| item.profile_id == hint.profile_id && item.kind == hint.kind) else {
            attempt.rollback().await?;
            return Ok(None);
        };
        if locked.document_id == hint.document_id
            && locked.candidate_row_id == hint.candidate_row_id
            && upload_id(&locked) == upload_id(&hint)
            && decision_profiles(&locked, decision) == (family, destination)
        {
            attempt.commit().await?;
            return Ok(Some(locked));
        }
        attempt.rollback().await?;
        hint = locked;
    }
    Err(Error::Lifecycle(SOURCE_CHANGED.into()))
}

/// Fetch the hint for a caller that does not need a separate authorization check.
pub(crate) async fn lock_review_decision(
    conn: &mut PgConnection,
    id: Uuid,
    decision: Decision<'_>,
) -> Result<Option<ReviewItem>> {
    match get_item(conn, id).await? {
        Some(hint) => lock_review_item(conn, hint, decision).await,
        None => Ok(None),
    }
}

async fn linked_study_profiles(conn: &mut PgConnection, document: Uuid) -> Result<BTreeSet<Uuid>> {
    let profiles: Vec<Uuid> =
        sqlx::query_scalar("select distinct profile_id from imaging_study where report_document_id = $1")
            .bind(document)
            .fetch_all(conn)
            .await?;
    Ok(profiles.into_iter().collect())
}

/// Take profile share locks in ascending UUID order before locking dependent rows.
pub async fn lock_existing_profiles(conn: &mut PgConnection, profiles: &BTreeSet<Uuid>) -> Result<BTreeSet<Uuid>> {
    let mut locked = BTreeSet::new();
    for &profile in profiles {
        if lock_profile_for_share(conn, profile).await? {
            locked.insert(profile);
        }
    }
    Ok(locked)
}

/// Fence deletion of the upload owner and the profiles of any studies it may restore. Then lock the
/// owner's copies of the files and the documents it holds for them, as filing a document takes them
/// (the file, then the document), in one order. Creating, reactivating and restoring the documents
/// then waits for nothing another upload of the same files holds while it waits for this one.
pub async fn lock_upload_profiles(conn: &mut PgConnection, owner: Uuid, hashes: &[&str]) -> Result<BTreeSet<Uuid>> {
    let profiles: Vec<Uuid> = sqlx::query_scalar(
        "select distinct s.profile_id from document d join imaging_study s on s.report_document_id = d.id
         where d.profile_id = $1 and encode(d.blob_sha256, 'hex') = any($2)",
    )
    .bind(owner)
    .bind(hashes)
    .fetch_all(&mut *conn)
    .await?;
    let mut profiles: BTreeSet<Uuid> = profiles.into_iter().collect();
    profiles.insert(owner);
    let locked = lock_existing_profiles(conn, &profiles).await?;
    if !locked.contains(&owner) {
        return Err(Error::NotFound("The upload profile is unavailable.".into()));
    }
    let hashes: BTreeSet<String> = hashes.iter().map(|sha| sha.to_ascii_lowercase()).collect();
    for sha in &hashes {
        lock_blob(conn, owner, sha, true).await?;
    }
    let hashes: Vec<String> = hashes.into_iter().collect();
    sqlx::query(
        "select id from document where profile_id = $1 and encode(blob_sha256, 'hex') = any($2)
         order by id for no key update",
    )
    .bind(owner)
    .bind(&hashes)
    .execute(&mut *conn)
    .await?;
    Ok(locked)
}

/// Lock the studies to restore after locking every involved profile. A new link to an
/// unlocked profile requires rolling back the upload savepoint and trying again.
pub async fn try_lock_retracted_studies(
    conn: &mut PgConnection,
    document: Uuid,
    profiles: &BTreeSet<Uuid>,
) -> Result<Option<BTreeSet<Uuid>>> {
    // A retraction holds this row exclusively before changing any study.
    let row: Option<(Option<Uuid>, String)> =
        sqlx::query_as("select profile_id, status from document where id = $1 for share")
            .bind(document)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((owner, status)) = row else {
        return Ok(Some(BTreeSet::new()));
    };
    if status != "active" {
        return Ok(Some(BTreeSet::new()));
    }
    if owner.is_some_and(|owner| !profiles.contains(&owner))
        || !linked_study_profiles(conn, document).await?.is_subset(profiles)
    {
        return Ok(None);
    }
    let locked_profiles: Vec<Uuid> = profiles.iter().copied().collect();
    let rows: Vec<Uuid> = sqlx::query_scalar(
        "select profile_id from imaging_study where report_document_id = $1 and status = 'retracted'
         and starts_with(status_reason, $2) and profile_id = any($3) order by id for update",
    )
    .bind(document)
    .bind(RETRACTED_WITH_DOCUMENT)
    .bind(&locked_profiles)
    .fetch_all(conn)
    .await?;
    Ok(Some(rows.into_iter().collect()))
}

pub(crate) async fn lock_retracted_study_profiles(conn: &mut PgConnection, document: Uuid) -> Result<BTreeSet<Uuid>> {
    for _ in 0..MAX_REASSIGN_RETRIES {
        let owner = document_owner(conn, document).await?.flatten();
        let mut profiles = linked_study_profiles(conn, document).await?;
        profiles.extend(owner);
        let mut attempt = conn.begin().await?;
        let locked = lock_existing_profiles(&mut attempt, &profiles).await?;
        if let Some(profiles) = try_lock_retracted_studies(&mut attempt, document, &locked).await? {
            attempt.commit().await?;
            return Ok(profiles);
        }
        attempt.rollback().await?;
    }
    Err(Error::Lifecycle(format!(
        "the studies linked to document {document} changed repeatedly"
    )))
}

/// Lock a dataset for comparison. Keep both the dataset profile and the current document owner
/// alive before taking either row lock. None when the dataset is gone or its genome file retracted.
pub async fn lock_clinvar_dataset(
    conn: &mut PgConnection,
    dataset: Uuid,
    profile: Uuid,
    document: Option<Uuid>,
) -> Result<Option<(String, String, Option<NaiveDate>)>> {
    for _ in 0..MAX_REASSIGN_RETRIES {
        let owner = match document {
            Some(id) => match document_owner(conn, id).await? {
                Some(owner) => owner,
                None => return Ok(None),
            },
            None => None,
        };
        let mut attempt = conn.begin().await?;
        let mut owner_exists = true;
        for id in sorted_profiles([Some(profile), owner]) {
            let exists = lock_profile_for_share(&mut attempt, id).await?;
            if id == profile && !exists {
                return Ok(None);
            }
            owner_exists &= exists;
        }
        if let Some(document) = document {
            if !owner_exists || lock_document_row(&mut attempt, document, DocumentLock::Share).await? != Some(owner) {
                attempt.rollback().await?;
                continue;
            }
            let active: bool = sqlx::query_scalar("select status <> 'retracted' from document where id = $1")
                .bind(document)
                .fetch_one(&mut *attempt)
                .await?;
            if !active {
                return Ok(None);
            }
        }
        let dataset = sqlx::query_as(
            "select status, build, clinvar_compared from genome_dataset
             where id = $1 and profile_id = $2 and document_id is not distinct from $3 for update",
        )
        .bind(dataset)
        .bind(profile)
        .bind(document)
        .fetch_optional(&mut *attempt)
        .await?;
        attempt.commit().await?;
        return Ok(dataset);
    }
    // Still current, only moving: fail so the job runs again, rather than report it no longer current.
    Err(Error::Lifecycle(format!(
        "the genome file of dataset {dataset} changed profiles repeatedly"
    )))
}

/// Lock existing alerts after the comparison has locked its profile, document and dataset.
pub async fn lock_prior_clinvar_items(
    conn: &mut PgConnection,
    profile: Uuid,
    variation: i64,
    release: &str,
) -> Result<Vec<(Uuid, bool, bool)>> {
    Ok(sqlx::query_as(
        "select r.id, r.status = 'open', coalesce((r.payload->>'unconfirmed')::boolean, false)
         from review_item r join genome_event g on g.id = r.ref_id join genome_dataset d on d.id = g.dataset_id
         where r.kind = 'genome_reinterpretation' and r.profile_id = $1 and g.variation_id = $2
         and g.release_to = $3 and d.status <> 'retracted' and not exists
         (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted')
         order by r.created_at, r.id for update of r",
    )
    .bind(profile)
    .bind(variation)
    .bind(release)
    .fetch_all(conn)
    .await?)
}

/// Retraction already has the exclusive writer lock for the profile of both genome documents.
/// This lets the handover move each alert to another current dataset of that profile.
pub async fn lock_clinvar_handover_items(conn: &mut PgConnection, document: Uuid) -> Result<Vec<(Uuid, Value)>> {
    Ok(sqlx::query_as(
        "select id, payload from review_item where document_id = $1 and status = 'open'
         and kind = 'genome_reinterpretation' order by id for update",
    )
    .bind(document)
    .fetch_all(conn)
    .await?)
}

/// Keep a source's current and proposed owners alive before taking its row lock. A key-share lock is
/// enough to hold off profile deletion, and it lets the profile's ordinary writers go on: a disconnect
/// holds these locks through the vendor's revocation request.
pub(crate) async fn lock_source_for_review(
    conn: &mut PgConnection,
    id: Uuid,
    destination: Option<Uuid>,
    deleting: bool,
) -> Result<bool> {
    for _ in 0..MAX_REASSIGN_RETRIES {
        let Some(owner): Option<Option<Uuid>> = sqlx::query_scalar("select profile_id from source where id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
        else {
            return Ok(false);
        };
        let mut attempt = conn.begin().await?;
        let mut owner_exists = true;
        for profile in sorted_profiles([owner, destination]) {
            let exists = lock_profile_for_key_share(&mut attempt, profile).await?;
            if Some(profile) == owner {
                owner_exists = exists;
            }
        }
        if owner_exists {
            let sql = if deleting {
                "select profile_id from source where id = $1 for update"
            } else {
                "select profile_id from source where id = $1 for no key update"
            };
            let current: Option<Option<Uuid>> = sqlx::query_scalar(sql).bind(id).fetch_optional(&mut *attempt).await?;
            match current {
                // Deleted while this waited: gone, as on the first read.
                None => {
                    attempt.rollback().await?;
                    return Ok(false);
                }
                Some(current) if current == owner => {
                    attempt.commit().await?;
                    return Ok(true);
                }
                Some(_) => {}
            }
        }
        attempt.rollback().await?;
    }
    Err(Error::Lifecycle(format!("source {id} changed profiles repeatedly")))
}

/// Keep the profile alive before taking the shared lock on its copy of an upload.
pub async fn lock_blob_for_upload(conn: &mut PgConnection, profile: Uuid, sha: &str) -> Result<()> {
    if !lock_profile_for_share(conn, profile).await? {
        return Err(Error::NotFound("The upload profile is unavailable.".into()));
    }
    lock_blob(conn, profile, sha, true).await
}

/// Use the write mode needed by MCP mutations before validating a queued change.
pub async fn lock_mcp_change_profile(conn: &mut PgConnection, id: Uuid) -> Result<Option<ReviewItem>> {
    let Some(hint) = get_item(conn, id).await?.filter(|item| item.kind == MCP_CHANGE_KIND) else {
        return Ok(None);
    };
    let Some(profile) = hint.profile_id else {
        return Ok(None);
    };
    if !lock_profile_for_update(conn, profile).await? {
        return Ok(None);
    }
    Ok(get_item(conn, id)
        .await?
        .filter(|item| item.kind == MCP_CHANGE_KIND && item.profile_id == Some(profile)))
}

/// A proposal writes labels only on its own profile, which the caller locked for writing.
pub async fn lock_mcp_change_documents(
    conn: &mut PgConnection,
    profile: Uuid,
    documents: &BTreeSet<Uuid>,
) -> Result<()> {
    for &document in documents {
        if !lock_document_for_profile(conn, document, profile).await? {
            return Err(Error::Lifecycle(SOURCE_CHANGED.into()));
        }
    }
    Ok(())
}

/// Finish locking a queued decision after taking any document locks the decision needs.
pub async fn lock_mcp_change_after_dependencies(conn: &mut PgConnection, hint: &ReviewItem) -> Result<ReviewItem> {
    lock_mcp_change_item(conn, hint, false).await
}

/// Allow acceptance to replay if another reviewer completed the same transfer during verification.
pub(crate) async fn lock_mcp_import_after_dependencies(
    conn: &mut PgConnection,
    hint: &ReviewItem,
) -> Result<ReviewItem> {
    lock_mcp_change_item(conn, hint, true).await
}

async fn lock_mcp_change_item(conn: &mut PgConnection, hint: &ReviewItem, allow_replay: bool) -> Result<ReviewItem> {
    let item: ReviewItem = sqlx::query_as("select * from review_item where id = $1 and kind = $2 for update")
        .bind(hint.id)
        .bind(MCP_CHANGE_KIND)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| Error::NotFound("No such proposal.".into()))?;
    if item.profile_id != hint.profile_id
        || item.proposed_by_token != hint.proposed_by_token
        || item.document_id != hint.document_id
        || item.ref_table != hint.ref_table
        || item.ref_id != hint.ref_id
        || item.payload != hint.payload
    {
        return Err(Error::Lifecycle(SOURCE_CHANGED.into()));
    }
    let replay = allow_replay && hint.status == "open" && item.status == "accepted";
    if !replay && item.status != hint.status {
        return Err(Error::Review("This proposal is no longer open.".into()));
    }
    Ok(item)
}

/// With the profile held, lock the blob before checking for a duplicate. The exclusive
/// lock keeps another upload from creating a duplicate between this check and dispatch.
pub(crate) async fn lock_upload_duplicate(
    conn: &mut PgConnection,
    profile: Uuid,
    digest: &[u8],
    sha: &str,
) -> Result<Option<Uuid>> {
    lock_blob(conn, profile, sha, false).await?;
    Ok(
        sqlx::query_scalar("select id from document where profile_id = $1 and blob_sha256 = $2 for update")
            .bind(profile)
            .bind(digest)
            .fetch_optional(conn)
            .await?,
    )
}
