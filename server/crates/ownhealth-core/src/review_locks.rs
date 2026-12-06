//! Lock order for document, review and imaging mutations.
//!
//! | Order | Lock |
//! | --- | --- |
//! | 1 | Profiles in ascending UUID order, in the strongest mode needed |
//! | 2 | Export advisory locks, when needed, before the document |
//! | 3 | Document rows, before inserts that reference them or decisions on their review items |
//! | 4 | Imaging zip advisory lock, then its `imaging_import` row, or the `candidate_row` |
//! | 5 | Review items |
//!
//! A move that locks grants takes them before locking the document.
//! Profile deletion locks the profile exclusively before any dependent rows. Its FK-driven
//! deletion passes can then visit those tables in a different order. Call these helpers inside
//! the transaction that does the work. When an unlocked hint becomes stale, roll back the
//! savepoint before trying another set of locks. A caller that already holds some locks must
//! enter at the corresponding step and keep them through the mutation.

use serde_json::Value;
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::access::{lock_profile_for_share, lock_profile_for_update};
use crate::documents::{lock_blob, lock_exports};
use crate::review::{ReviewItem, family_approval_profile, get_item, identity_destination};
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
}

async fn export_document(conn: &mut PgConnection, id: Uuid) -> Result<Option<ExportDocument>> {
    Ok(sqlx::query_as(
        "select profile_id, case when flags ? 'cgm_csv' then 'cgm_csv' when flags ? 'garmin' then 'garmin' \
         when flags ? 'strava' then 'strava' when flags ? 'fitbit_takeout' then 'fitbit_takeout' end as export_kind,
         mime, flags ? 'shc' as shc from document where id = $1",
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
    family_import: bool,
) -> Result<bool> {
    let hint = export_document(conn, id).await?;
    if hint.as_ref().and_then(|row| row.profile_id) != owner
        || hint
            .as_ref()
            .is_some_and(|row| imports_family_members(&row.mime, row.shc))
            != family_import
    {
        return Ok(false);
    }
    lock_export_document(conn, id, hint.as_ref()).await
}

/// Lock the owner and any destination before changing a document. A family-producing import
/// needs the stronger profile lock for retracting its family members.
pub async fn lock_document_for_change(conn: &mut PgConnection, id: Uuid, destination: Option<Uuid>) -> Result<()> {
    for _ in 0..MAX_REASSIGN_RETRIES {
        let hint = export_document(conn, id).await?;
        let owner = hint.as_ref().and_then(|row| row.profile_id);
        let family = hint
            .as_ref()
            .filter(|row| imports_family_members(&row.mime, row.shc))
            .and_then(|row| row.profile_id);
        let mut attempt = conn.begin().await?;
        let mut owner_exists = true;
        for profile in sorted_profiles([owner, destination]) {
            let exists = lock_profile(&mut attempt, profile, family).await?;
            if Some(profile) == owner {
                owner_exists = exists;
            }
        }
        if owner_exists && lock_export_document(&mut attempt, id, hint.as_ref()).await? {
            attempt.commit().await?;
            return Ok(());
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

/// Keep an upload and its profile alive while an importer writes a study or its review item.
pub async fn lock_imaging_import_for_job(conn: &mut PgConnection, id: Uuid, profile: Uuid) -> Result<bool> {
    if !lock_profile_for_share(conn, profile).await? {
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
            .filter(|row| imports_family_members(&row.mime, row.shc))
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
