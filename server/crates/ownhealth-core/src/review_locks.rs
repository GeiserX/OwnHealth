//! The lock plans of document, review and imaging mutations. Each entry point here describes what its
//! path touches as a [`LockPlan`] and takes the locks through [`lock_planned`] or [`LockSet::acquire`]
//! ([`crate::lock_set`] holds the order and the only statements that take these locks). Call them
//! inside the transaction that does the work. A caller that already holds some locks must hold every
//! lock of a lower step that the plan names: [`try_lock_document_change`] checks that for the routes
//! that lock profiles and grants themselves.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;

use serde_json::Value;
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::blobs::BlobOwner;
use crate::documents::RETRACTED_WITH_DOCUMENT;
use crate::fhir::versions::reviewed_candidates;
use crate::lock_set::{
    BlobMode, Gathered, Held, LockPlan, LockSet, MAX_LOCK_ATTEMPTS, RowMode, lock_planned, lock_profile,
    share_documents_now,
};
use crate::review::{MCP_CHANGE_KIND, ReviewItem, family_approval_profile, get_item, identity_destination};
use crate::{Error, Result};

pub const MAX_REASSIGN_RETRIES: usize = MAX_LOCK_ATTEMPTS;
/// Why a re-derivation stops: a result it would replace names a profile or a document it does not hold.
pub const RESULTS_ARRIVED: &str = "new results arrived while the stored ones were derived again; try again";
pub const SOURCE_CHANGED: &str = "the review item's source changed repeatedly during the decision";

/// The ordinary-family documents profile `$1` holds for the files of digests `$2` (lower-case hex),
/// as an upload and an export import read them: the predicates match `document_profile_blob`
/// (owner, digest, cycle family), so the read is one index lookup per file, never a pass over every
/// document of the profile. Public for the plan test in `ownhealth/tests/review_lock_order.rs`.
#[doc(hidden)]
pub const DOCUMENTS_FOR_FILES: &str = "select id from document where coalesce(profile_id, household_id) = $1 \
    and profile_id = $1 and blob_sha256 = any(array(select decode(sha, 'hex') from unnest($2::text[]) sha)) \
    and (doc_type is not distinct from 'cycle') = false \
    order by id";

/// Profile deletion must fence off every decision before following its foreign keys.
pub(crate) async fn lock_profile_for_delete(conn: &mut PgConnection, id: Uuid) -> Result<bool> {
    lock_profile(conn, id, RowMode::Update).await
}

/// Owner hint. The outer option distinguishes a missing document from a household document.
async fn document_owner(conn: &mut PgConnection, id: Uuid) -> Result<Option<Option<Uuid>>> {
    Ok(sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(id)
        .fetch_optional(conn)
        .await?)
}

/// The profile mode a document's owner needs: a write when the change can rewrite the profile.
fn owner_mode(write: bool) -> RowMode {
    if write { RowMode::NoKeyUpdate } else { RowMode::Share }
}

struct AssignedDocument(Uuid);

impl LockPlan for AssignedDocument {
    type Out = Uuid;

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, _: Option<&'a Held>) -> Gathered<'a, Uuid> {
        Box::pin(async move {
            let Some(owner) = document_owner(conn, self.0).await?.flatten() else {
                return Ok(None);
            };
            let mut set = LockSet::new();
            set.profile(owner, RowMode::Share).document(self.0, RowMode::Share);
            Ok(Some((set, owner)))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(format!(
            "document {} was reassigned repeatedly during bulk approval",
            self.0
        ))
    }
}

/// Lock an assigned document together with its current profile, retrying a move.
pub async fn lock_assigned_document(conn: &mut PgConnection, id: Uuid) -> Result<Option<Uuid>> {
    Ok(lock_planned(conn, &mut AssignedDocument(id))
        .await?
        .map(|(owner, _)| owner))
}

/// With the requested profile already locked, stabilize a document selected for that profile.
/// Release the document lock if the owner changed.
pub async fn lock_document_for_profile(conn: &mut PgConnection, id: Uuid, profile: Uuid) -> Result<bool> {
    let mut attempt = conn.begin().await?;
    LockSet::new()
        .document(id, RowMode::Share)
        .acquire(&mut attempt)
        .await?;
    let matched = document_owner(&mut attempt, id).await? == Some(Some(profile));
    if matched {
        attempt.commit().await?;
    } else {
        attempt.rollback().await?;
    }
    Ok(matched)
}

#[derive(PartialEq, sqlx::FromRow)]
struct ExportDocument {
    id: Uuid,
    profile_id: Option<Uuid>,
    export_kind: Option<String>,
    mime: String,
    shc: bool,
    genomics: bool,
    /// A cycle CSV original, or a file whose sources back cycle records: its change takes the profile's
    /// period lock (`cycle_history::lock_profile_periods`) before the document row.
    cycle: bool,
    sha: String,
}

async fn export_document(conn: &mut PgConnection, id: Uuid) -> Result<Option<ExportDocument>> {
    Ok(export_documents(conn, &[id]).await?.pop())
}

/// What a change takes for each of `ids` that exists, in one statement, in id order.
async fn export_documents(conn: &mut PgConnection, ids: &[Uuid]) -> Result<Vec<ExportDocument>> {
    Ok(sqlx::query_as(
        "select id, profile_id, case when flags ? 'cgm_csv' then 'cgm_csv' when flags ? 'garmin' then 'garmin' \
         when flags ? 'strava' then 'strava' when flags ? 'fitbit_takeout' then 'fitbit_takeout' end as export_kind,
         mime, flags ? 'shc' as shc, coalesce(doc_type = 'genomics', false) as genomics,
         coalesce(doc_type = 'cycle', false) or exists (select 1 from src s where s.document_id = document.id \
           and (exists (select 1 from cycle_entry e where e.src_id = s.id) \
             or exists (select 1 from cycle_interval i where i.src_id = s.id) \
             or exists (select 1 from cycle_source_link l where l.src_id = s.id))) as cycle,
         encode(blob_sha256, 'hex') as sha from document where id = any($1) order by id",
    )
    .bind(ids)
    .fetch_all(conn)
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

    /// The owner, its export key and the row itself, as a change of the document takes them.
    fn add_to(&self, set: &mut LockSet, id: Uuid) {
        if let Some(owner) = self.profile_id {
            set.profile(owner, owner_mode(self.needs_profile_write()));
            if let Some(kind) = &self.export_kind {
                set.export(owner, kind);
            }
            if self.cycle {
                set.export(owner, crate::cycle_history::PERIOD_LOCK_KIND);
            }
        }
        set.document(id, RowMode::Update);
    }
}

/// What a change of a document found under its locks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentState {
    /// None when the document does not exist; otherwise its profile, None for a household document.
    pub owner: Option<Option<Uuid>>,
    /// Whether the change can rewrite the owner profile (family members, genome handover).
    pub needs_profile_write: bool,
    /// For the document and each document it brought in (an export's ECGs), the active documents it
    /// brought in, each locked with it, by id. A change withdraws only these: a child that becomes
    /// active after the locks were taken is not locked, and stays as it is.
    pub tree: BTreeMap<Uuid, Vec<Uuid>>,
    /// The other active exports of the same reimported kind and profile as a document of the tree
    /// (`documents::REIMPORTED_EXPORTS`), locked with it: a retraction imports these again, and only
    /// these (`retract::reimport_kind`).
    pub peers: BTreeSet<Uuid>,
    /// Everything the plan locked, a move's destination files and mail-move locks included
    /// (`documents::rekey_document` checks those).
    pub(crate) set: LockSet,
    /// What the plan's acquisition took: the claims of a move's destination copies come from it.
    pub(crate) held: Held,
}

impl DocumentState {
    /// The imaging studies the plan locked with the document (a retraction's live linked studies), by id.
    pub fn studies(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.set.studies()
    }

    /// The open review items of the document the plan locked with their decision locks, by id: what a
    /// move or a retraction dismisses. An item filed after the locks waits for the document row.
    pub fn dismissals(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.set.review_items()
    }

    /// Whether the plan took `profile`'s cycle period lock (`cycle_history::lock_profile_periods`) with
    /// the document: it did when a document of the tree held cycle data as the locks were taken.
    pub fn holds_cycle_periods(&self, profile: Uuid) -> bool {
        self.set.has_export(profile, crate::cycle_history::PERIOD_LOCK_KIND)
    }

    /// Whether these are the locks of a change of `document` with `destination`: the document is the
    /// root of the tree and the destination's profile is locked, or the plan found no document.
    pub fn is_move_of(&self, document: Uuid, destination: Option<Uuid>) -> bool {
        self.owner.is_none()
            || (self.tree.contains_key(&document) && destination.is_none_or(|to| self.set.profiles().any(|p| p == to)))
    }
}

/// A change of one document: its owner and export key, any destination (and the destination's lock on
/// the same bytes), the profiles of studies it reports on, and every active document it brought in, with
/// their owners and export keys. A move and a retraction withdraw those children with it.
struct DocumentChange {
    id: Uuid,
    destination: Option<Uuid>,
    with_studies: bool,
}

impl DocumentChange {
    async fn read(&self, conn: &mut PgConnection) -> Result<(LockSet, DocumentState)> {
        let mut set = LockSet::new();
        if let Some(destination) = self.destination {
            set.profile(destination, RowMode::Share);
        }
        let Some(row) = export_document(conn, self.id).await? else {
            let state = DocumentState {
                owner: None,
                needs_profile_write: false,
                tree: BTreeMap::new(),
                peers: BTreeSet::new(),
                set: set.clone(),
                held: Held::default(),
            };
            return Ok((set, state));
        };
        row.add_to(&mut set, self.id);
        let moving = self
            .destination
            .is_some_and(|destination| row.profile_id != Some(destination));
        if moving {
            // A file that imports family members adds a shared relative's endpoint on the destination,
            // a write there as on the owner.
            if let Some(destination) = self.destination
                && imports_family_members(&row.mime, row.shc)
            {
                set.profile(destination, RowMode::NoKeyUpdate);
            }
            // The move's copies for the destination (the file, its page images and OCR layers, inbox
            // raw files) and the mail-move locks, before any document row.
            crate::documents::add_move_locks(conn, self.id, row.profile_id, self.destination, &mut set).await?;
        }
        if moving || self.with_studies {
            // A move and a retraction dismiss the document's open review items: their decision locks (a
            // family candidate writes its profile; a failed job names the profile it ran for, which can
            // be another one than the document's now) come with the plan, not after the document row.
            let open: Vec<ReviewItem> =
                sqlx::query_as("select * from review_item where document_id = $1 and status = 'open' order by id")
                    .bind(self.id)
                    .fetch_all(&mut *conn)
                    .await?;
            for item in &open {
                add_decision(&mut *conn, &mut set, item, Decision::Change, Some(row.profile_id)).await?;
            }
        }
        if self.with_studies {
            for profile in linked_study_profiles(conn, self.id).await? {
                set.profile(profile, RowMode::Share);
            }
            // The live studies the report's retraction takes with it.
            let studies: Vec<Uuid> = sqlx::query_scalar(
                "select id from imaging_study where report_document_id = $1 \
                 and status in ('current', 'provisional') order by id",
            )
            .bind(self.id)
            .fetch_all(&mut *conn)
            .await?;
            for study in studies {
                set.study(study);
            }
        }
        // The active documents it brought in, at any depth, one level of the tree per query: no index
        // serves the parent flag, so a query per node would scan `document` once per child.
        let mut tree: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
        let mut level = vec![self.id];
        loop {
            let parents: BTreeSet<Uuid> = level.drain(..).filter(|id| !tree.contains_key(id)).collect();
            if parents.is_empty() {
                break;
            }
            for &parent in &parents {
                tree.insert(parent, Vec::new());
            }
            let children = active_children(conn, &parents).await?;
            let ids: Vec<Uuid> = children.iter().map(|(_, child)| *child).collect();
            // the children's owners and export keys in one more statement for the level
            for row in export_documents(conn, &ids).await? {
                row.add_to(&mut set, row.id);
            }
            for (parent, child) in children {
                tree.entry(parent).or_default().push(child);
                level.push(child);
            }
        }
        let members: Vec<Uuid> = tree.keys().copied().collect();
        if moving || self.with_studies {
            // The other reports that repeat a result of these files keep it (#632): each gets a result of its own, or a
            // card. Only a move or a retraction withdraws results. An import does not ask for these reports: the OCR job
            // holds its document before this plan, so a wait for one of them could close a cycle.
            let citing: Vec<Uuid> = sqlx::query_scalar(
                "with leaving as ( \
                   select id from observation where document_id = any($1) and status in ('current', 'provisional') \
                   union select o.id from src s join observation o on o.src_id = s.id \
                     where s.document_id = any($1) and o.status in ('current', 'provisional')) \
                 select distinct l.document_id from leaving join observation_link l on l.observation_id = leaving.id \
                 where l.document_id is not null and l.document_id <> all($1)",
            )
            .bind(&members)
            .fetch_all(&mut *conn)
            .await?;
            for document in citing {
                set.document(document, RowMode::KeyShare);
            }
            // The documents that these files name. A move or a retraction changes a row more than once, and from the
            // second time on PostgreSQL checks these names again, although they stay the same. A change of a named one
            // holds the reports that cite it, so a check that waits for it could close a cycle (#632).
            for document in named_documents(&mut *conn, &members).await? {
                set.document(document, RowMode::KeyShare);
            }
        }
        // A retraction that removes samples imports the profile's other exports of the kind again,
        // which writes their rows: they are locked with the tree, in the same id order.
        let peers: BTreeSet<Uuid> = crate::documents::export_peers(conn, &members)
            .await?
            .into_iter()
            .collect();
        for &peer in &peers {
            set.document(peer, RowMode::NoKeyUpdate);
        }
        let state = DocumentState {
            owner: Some(row.profile_id),
            needs_profile_write: row.needs_profile_write(),
            tree,
            peers,
            set: set.clone(),
            held: Held::default(),
        };
        Ok((set, state))
    }
}

impl LockPlan for DocumentChange {
    type Out = DocumentState;

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, _: Option<&'a Held>) -> Gathered<'a, DocumentState> {
        Box::pin(async move { Ok(Some(self.read(conn).await?)) })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(format!(
            "document {} changed repeatedly while locking its export",
            self.id
        ))
    }
}

/// The active children of `parents`, as (parent, child) pairs, each parent's children in id order: one
/// statement, so one pass over `document` for the whole level.
async fn active_children(conn: &mut PgConnection, parents: &BTreeSet<Uuid>) -> Result<Vec<(Uuid, Uuid)>> {
    let keys: Vec<String> = parents.iter().map(Uuid::to_string).collect();
    let rows: Vec<(String, Uuid)> = sqlx::query_as(
        "select flags->>'parent_document', id from document \
         where flags->>'parent_document' = any($1) and status = 'active' order by 1, id",
    )
    .bind(&keys)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(parent, child)| Some((Uuid::parse_str(&parent).ok()?, child)))
        .collect())
}

async fn lock_document_change(
    conn: &mut PgConnection,
    id: Uuid,
    destination: Option<Uuid>,
    with_studies: bool,
) -> Result<DocumentState> {
    let mut plan = DocumentChange {
        id,
        destination,
        with_studies,
    };
    // A move or a retraction closes the file's shared-relative placements, which writes its household's
    // history: the head comes before every lock of the plan. A first family import may add placements
    // before the plan holds the profile: then the plan starts over with the head first.
    let mut head = crate::family::intake::lock_for_document_event(&mut *conn, id).await?;
    for _ in 0..MAX_LOCK_ATTEMPTS {
        let mut attempt = conn.begin().await?;
        let (mut state, held) = lock_planned(&mut attempt, &mut plan)
            .await?
            .ok_or_else(|| plan.exhausted())?;
        if !head && crate::family::intake::tracked(&mut attempt, id).await? {
            attempt.rollback().await?;
            head = crate::family::intake::lock_for_document_event(&mut *conn, id).await?;
            continue;
        }
        attempt.commit().await?;
        state.held = held;
        return Ok(state);
    }
    Err(plan.exhausted())
}

/// Lock the owner, write claims for `files` (hex sha256s), and the root document row for a change
/// that writes OCR or PDF word layers, without discovering children or export peers. Rereads the
/// owner under those locks so a concurrent move forces a replan with the new owner. Returns the
/// owner and the [`crate::blobs::Claim`] its writer needs, or `None` when the document does not
/// exist.
pub async fn lock_document_writing(
    conn: &mut PgConnection,
    id: Uuid,
    files: &[String],
) -> Result<Option<(BlobOwner, crate::blobs::Claim)>> {
    let mut plan = FilesOwner {
        id,
        writes: files.to_vec(),
    };
    let (owner, held) = lock_planned(conn, &mut plan).await?.ok_or_else(|| plan.exhausted())?;
    match owner {
        Some(profile) => {
            let owner = BlobOwner::of_document(profile, id);
            let claim = crate::blobs::Claim::of_held(&held, files.iter().map(|sha| (owner, sha.as_str())))?;
            Ok(Some((owner, claim)))
        }
        None => Ok(None),
    }
}

/// Lock the owner and any destination before changing a document, with the documents it brought in.
pub async fn lock_document_for_change(
    conn: &mut PgConnection,
    id: Uuid,
    destination: Option<Uuid>,
) -> Result<DocumentState> {
    lock_document_change(conn, id, destination, false).await
}

/// The owner and the row of a document whose OCR layers are recorded: the locks a change of the
/// document takes for the row itself, without the documents it brought in or its export peers, which
/// OCR never touches. When `writes` is non-empty, their write claims join the plan before the row.
struct FilesOwner {
    id: Uuid,
    writes: Vec<String>,
}

impl LockPlan for FilesOwner {
    type Out = Option<Option<Uuid>>;

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, _: Option<&'a Held>) -> Gathered<'a, Self::Out> {
        Box::pin(async move {
            let mut set = LockSet::new();
            let Some(row) = export_document(conn, self.id).await? else {
                return Ok(Some((set, None)));
            };
            row.add_to(&mut set, self.id);
            let owner_key = row.profile_id.unwrap_or(self.id);
            for sha in &self.writes {
                set.blob(owner_key, sha, BlobMode::Shared);
            }
            Ok(Some((set, Some(row.profile_id))))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(format!("document {} moved repeatedly while recording its OCR", self.id))
    }
}

/// Keep the file owner stable through recording OCR layers and importing their rows.
pub async fn lock_files_owner(conn: &mut PgConnection, id: Uuid) -> Result<Option<BlobOwner>> {
    let mut plan = FilesOwner { id, writes: Vec::new() };
    let (owner, _) = lock_planned(conn, &mut plan).await?.ok_or_else(|| plan.exhausted())?;
    Ok(owner.map(|owner| BlobOwner::of_document(owner, id)))
}

/// Retraction can also change studies that still link to the report after it moved profiles.
pub async fn lock_document_for_retraction(conn: &mut PgConnection, id: Uuid) -> Result<DocumentState> {
    lock_document_change(conn, id, None, true).await
}

/// The profiles a change of the document would lock, and their modes, read without locks: what a
/// route that locks profiles and grants itself takes before [`try_lock_document_change`].
pub async fn document_change_profiles(
    conn: &mut PgConnection,
    id: Uuid,
    destination: Option<Uuid>,
) -> Result<BTreeMap<Uuid, RowMode>> {
    let plan = DocumentChange {
        id,
        destination,
        with_studies: false,
    };
    let (set, _) = plan.read(conn).await?;
    Ok(set.profile_modes())
}

/// After a route locked its profiles (`locked`, each in the mode [`document_change_profiles`] named or
/// stronger) and its grants, take the rest of a document change: the export keys, a move's destination
/// files and mail-move locks, the document, the documents it brought in and their peers. Returns what it
/// locked, for the change to use instead of locking again. None when the document's owner or its need
/// for a profile write is not what the route expected, or when the change now needs a profile the route
/// did not lock: the caller rolls back its savepoint and tries again.
pub async fn try_lock_document_change(
    conn: &mut PgConnection,
    id: Uuid,
    owner: Option<Uuid>,
    needs_profile_write: bool,
    destination: Option<Uuid>,
    locked: &BTreeMap<Uuid, RowMode>,
) -> Result<Option<DocumentState>> {
    let plan = DocumentChange {
        id,
        destination,
        with_studies: false,
    };
    let fits = |set: &LockSet, state: &DocumentState| {
        state.owner.flatten() == owner
            && (state.owner.is_none() || state.needs_profile_write == needs_profile_write)
            && set
                .profile_modes()
                .iter()
                .all(|(profile, mode)| locked.get(profile).is_some_and(|held| held >= mode))
    };
    let (want, state) = plan.read(conn).await?;
    if !fits(&want, &state) {
        return Ok(None);
    }
    let held = want.without_profiles().acquire(conn).await?;
    let (now, mut state) = plan.read(conn).await?;
    if !(fits(&now, &state) && want.covers(&now)) {
        return Ok(None);
    }
    // The route holds the profiles; the set records them with what this took.
    state.set = want;
    state.held = held;
    Ok(Some(state))
}

/// With the document locked, lock its open `pending_document` item and return the item's payload as
/// it is now, or None when the document or the item no longer waits for OCR. A PDF or OCR import adds
/// pages to the same open item under this row lock (`ingest_pdf::add_pending_pages`).
pub async fn lock_pending_pages(conn: &mut PgConnection, document: Uuid, item: Uuid) -> Result<Option<Value>> {
    LockSet::new().review_item(item).acquire(conn).await?;
    Ok(sqlx::query_scalar(
        "select r.payload from document d join review_item r on r.document_id = d.id
         where d.id = $1 and r.id = $2 and d.status = 'active'
         and d.ocr_state in ('off', 'not_needed') and r.status = 'open'",
    )
    .bind(document)
    .bind(item)
    .fetch_optional(conn)
    .await?)
}

#[derive(Clone, PartialEq, Eq, sqlx::FromRow)]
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
        let mut plan = OpenImagingItems(self.id);
        Ok(lock_planned(conn, &mut plan)
            .await?
            .map(|(ids, _)| ids)
            .unwrap_or_default())
    }
}

/// The open review items of an imaging upload. The importer opens one only under the upload's row
/// lock, which the caller holds, so the read under the locks names no new item.
struct OpenImagingItems(Uuid);

impl LockPlan for OpenImagingItems {
    type Out = Vec<Uuid>;

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, _: Option<&'a Held>) -> Gathered<'a, Vec<Uuid>> {
        Box::pin(async move {
            let ids: Vec<Uuid> = sqlx::query_scalar(
                "select id from review_item where kind = 'imaging_study' and status = 'open'
                 and ref_table = 'imaging_import' and ref_id = $1 order by id",
            )
            .bind(self.0)
            .fetch_all(conn)
            .await?;
            let mut set = LockSet::new();
            for id in &ids {
                set.review_item(*id);
            }
            Ok(Some((set, ids)))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(format!(
            "the open items of imaging upload {} changed repeatedly",
            self.0
        ))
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

/// An imaging upload's zip lock and row, as a decision, a settlement or a removal takes them.
fn add_imaging_import(set: &mut LockSet, id: Uuid, row: &ImagingImport) {
    set.blob(row.profile_id, &row.sha, BlobMode::Exclusive)
        .imaging_import(id, RowMode::Update);
}

struct ImagingUpload(Uuid);

impl LockPlan for ImagingUpload {
    type Out = ImagingImport;

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, held: Option<&'a Held>) -> Gathered<'a, ImagingImport> {
        Box::pin(async move {
            let Some(row) = imaging_import(conn, self.0).await? else {
                return Ok(None);
            };
            if held.is_some_and(|held| !held.has_profile(row.profile_id)) {
                return Ok(None);
            }
            let mut set = LockSet::new();
            set.profile(row.profile_id, RowMode::Share);
            add_imaging_import(&mut set, self.0, &row);
            Ok(Some((set, row)))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(format!("imaging upload {} changed repeatedly", self.0))
    }
}

/// An export's import: its owner and the owner's export key of `kind`, the document, and its peers (the
/// other active exports of its kind on the profile, which the import may queue again). A run queued for
/// a profile the export has left takes no profile lock and no peer: it locks the export's row alone,
/// reads it and stops. Without the profile first, a peer lock could wait for a deletion of the new
/// owner, which holds that profile and waits for this run's row.
struct ExportImport<'k> {
    id: Uuid,
    kind: &'k str,
    queued_for: Option<Uuid>,
}

/// A test's step for one document's export import, run between the plan's owner read and its peer
/// query: a move that commits there (`ExportImport`).
#[cfg(any(test, feature = "testing"))]
pub static BETWEEN_OWNER_AND_PEERS: std::sync::Mutex<Option<(Uuid, futures::future::BoxFuture<'static, ()>)>> =
    std::sync::Mutex::new(None);

impl LockPlan for ExportImport<'_> {
    type Out = (Option<Uuid>, BTreeSet<Uuid>);

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, _: Option<&'a Held>) -> Gathered<'a, Self::Out> {
        Box::pin(async move {
            let Some(owner) = document_owner(conn, self.id).await? else {
                return Ok(None);
            };
            let mut set = LockSet::new();
            let current = owner.filter(|owner| self.queued_for.is_none_or(|p| p == *owner));
            if let Some(owner) = current {
                set.profile(owner, RowMode::Share).export(owner, self.kind);
            }
            set.document(self.id, RowMode::NoKeyUpdate);
            #[cfg(any(test, feature = "testing"))]
            {
                let step = {
                    let mut hook = BETWEEN_OWNER_AND_PEERS
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if hook.as_ref().is_some_and(|(id, _)| *id == self.id) {
                        hook.take().map(|(_, step)| step)
                    } else {
                        None
                    }
                };
                if let Some(step) = step {
                    step.await;
                }
            }
            // the peers of the owner this read found and the set locks, never of an owner a move
            // committed after that read; a stale run, or a document with no owner, has none
            let peers: BTreeSet<Uuid> = match current {
                Some(owner) => crate::documents::export_peers_on(conn, &[self.id], Some(owner))
                    .await?
                    .into_iter()
                    .collect(),
                None => BTreeSet::new(),
            };
            for &peer in &peers {
                set.document(peer, RowMode::NoKeyUpdate);
            }
            Ok(Some((set, (owner, peers))))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(format!(
            "document {} was reassigned repeatedly during its import",
            self.id
        ))
    }
}

/// Lock an export for its import job, in the order a move or a retraction takes the same rows: the
/// owner, its export key of `kind`, then the document with its peers by id. Answers the owner under the
/// locks and the peers locked (`retract::reimport_kind` changes only those). None when the document is
/// gone.
pub async fn lock_export_import(
    conn: &mut PgConnection,
    id: Uuid,
    kind: &str,
    queued_for: Option<Uuid>,
) -> Result<Option<(Option<Uuid>, BTreeSet<Uuid>)>> {
    let mut plan = ExportImport { id, kind, queued_for };
    Ok(lock_planned(conn, &mut plan).await?.map(|(out, _)| out))
}

/// An import that files documents of its own for an export (an Apple Health ZIP's ECG CSVs): the
/// profile in the write mode the import needs, the profile's copies of the files it will file, the
/// documents the profile already holds for those files (filing brings a retracted one back and marks
/// it), then the export's row, in the lock order. Filing then waits for no file and no document while
/// the import holds the export's row.
struct ExportWithFiles<'f> {
    export: Uuid,
    profile: Uuid,
    files: &'f [String],
}

impl LockPlan for ExportWithFiles<'_> {
    type Out = ();

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, _: Option<&'a Held>) -> Gathered<'a, ()> {
        Box::pin(async move {
            let mut set = LockSet::new();
            set.profile(self.profile, RowMode::NoKeyUpdate);
            for sha in self.files {
                set.blob(self.profile, sha, BlobMode::Shared);
            }
            let filed: Vec<Uuid> = sqlx::query_scalar(DOCUMENTS_FOR_FILES)
                .bind(self.profile)
                .bind(self.files)
                .fetch_all(&mut *conn)
                .await?;
            for document in filed {
                set.document(document, RowMode::NoKeyUpdate);
            }
            set.document(self.export, RowMode::Update);
            Ok(Some((set, ())))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(format!(
            "the files of export {} changed repeatedly during its import",
            self.export
        ))
    }
}

/// Lock an export for an import that files the documents of `files` (lowercase SHA-256) on `profile`:
/// the profile, the files, the documents the profile holds for them, then the export's row, each in the
/// lock order ([`ExportWithFiles`]). False when the profile is gone. The caller reads the export under
/// these locks and checks that it is still active on the profile.
pub async fn lock_export_with_files(
    conn: &mut PgConnection,
    export: Uuid,
    profile: Uuid,
    files: &[String],
) -> Result<bool> {
    let files: BTreeSet<String> = files.iter().map(|sha| sha.to_ascii_lowercase()).collect();
    let files: Vec<String> = files.into_iter().collect();
    let mut plan = ExportWithFiles {
        export,
        profile,
        files: &files,
    };
    let (_, held) = lock_planned(conn, &mut plan).await?.ok_or_else(|| plan.exhausted())?;
    Ok(held.has_profile(profile))
}

/// Lock an upload before accepting, settling or removing its held studies.
pub async fn lock_imaging_import(conn: &mut PgConnection, id: Uuid) -> Result<Option<LockedImagingImport>> {
    Ok(lock_planned(conn, &mut ImagingUpload(id))
        .await?
        .map(|(row, _)| LockedImagingImport {
            id,
            profile_id: row.profile_id,
            sha: row.sha,
        }))
}

/// Keep the upload and profile alive during Orthanc I/O while allowing non-key profile updates.
pub async fn lock_imaging_import_for_job(conn: &mut PgConnection, id: Uuid, profile: Uuid) -> Result<bool> {
    let held = LockSet::new()
        .profile(profile, RowMode::KeyShare)
        .imaging_import(id, RowMode::KeyShare)
        .acquire(&mut *conn)
        .await?;
    if !held.has_profile(profile) {
        return Ok(false);
    }
    Ok(
        sqlx::query_scalar::<_, Uuid>("select id from imaging_import where id = $1 and profile_id = $2")
            .bind(id)
            .bind(profile)
            .fetch_optional(conn)
            .await?
            .is_some(),
    )
}

/// The open duplicate of an agent proposal, once the profile and the refreshed source are locked.
struct OpenAgentProposal<'p> {
    token: Option<Uuid>,
    hash: &'p str,
    profile: Uuid,
}

/// The open proposal's id, document and stored payload.
pub type AgentProposal = (Uuid, Option<Uuid>, Value);

impl LockPlan for OpenAgentProposal<'_> {
    type Out = Option<AgentProposal>;

    fn gather<'a>(
        &'a mut self,
        conn: &'a mut PgConnection,
        _: Option<&'a Held>,
    ) -> Gathered<'a, Option<AgentProposal>> {
        Box::pin(async move {
            let found: Option<AgentProposal> = sqlx::query_as(
                "select id, document_id, payload from review_item
                 where kind = 'agent_proposal' and proposed_by_token = $1
                 and payload->>'payload_hash' = $2 and profile_id = $3 and status = 'open' order by id limit 1",
            )
            .bind(self.token)
            .bind(self.hash)
            .bind(self.profile)
            .fetch_optional(conn)
            .await?;
            let mut set = LockSet::new();
            if let Some((id, _, _)) = &found {
                set.review_item(*id);
            }
            Ok(Some((set, found)))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle("the open agent proposal changed repeatedly".into())
    }
}

/// Once the profile and the refreshed source are locked, serialize updates to the open duplicate.
pub async fn lock_open_agent_proposal(
    conn: &mut PgConnection,
    token: Option<Uuid>,
    hash: &str,
    profile: Uuid,
) -> Result<Option<AgentProposal>> {
    let mut plan = OpenAgentProposal { token, hash, profile };
    Ok(lock_planned(conn, &mut plan).await?.and_then(|(found, _)| found))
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

/// A decision on a review item: the item's profile, its document's owner (with the whole document
/// change when accepting a move), its imaging upload, a family approval's profile written, its
/// candidate row and the item itself. A route that locked the move itself passes what it locked
/// (`prelocked`), and the plan takes those locks as they are instead of reading the move again: a child
/// that became active since is not in them, and the move leaves it alone.
struct ReviewDecision<'d> {
    first: ReviewItem,
    decision: Decision<'d>,
    prelocked: Option<&'d DocumentState>,
    /// Also lock, and wait for, the documents of the result an accept replaces. Only for the first locks of
    /// a request: a later plan already holds the candidate row, where a wait for a document can deadlock,
    /// so it leaves them to [`hold_replaced_result`].
    replaced: bool,
}

/// The two kinds of a changed value: an answer about the date order turns one into the other, under the same id
/// (#647).
const DATE_ORDER_KINDS: [&str; 2] = ["amended_report", "candidate_row"];

/// What a decision locked: the item as it is under the locks, and for an accepted move, the move's locks.
pub struct LockedDecision {
    pub item: ReviewItem,
    pub change: Option<DocumentState>,
}

/// What a decision on `item` takes besides a move of its document: the document's owner (`owner`, read
/// once by the caller) and row, the item's profile, a family approval's profile, its imaging upload, its
/// candidate row and the item.
async fn add_decision(
    conn: &mut PgConnection,
    set: &mut LockSet,
    item: &ReviewItem,
    decision: Decision<'_>,
    owner: Option<Option<Uuid>>,
) -> Result<()> {
    let (family, destination) = decision_profiles(item, decision);
    if let (Some(document), Some(owner)) = (item.document_id, owner) {
        if let Some(owner) = owner {
            set.profile(owner, RowMode::Share);
        }
        set.document(document, RowMode::KeyShare);
    }
    if let Some(profile) = item.profile_id {
        set.profile(profile, RowMode::Share);
    }
    if let Some(profile) = family {
        set.profile(profile, RowMode::NoKeyUpdate);
    }
    if let Some(profile) = destination {
        set.profile(profile, RowMode::Share);
    }
    if let Some(id) = upload_id(item)
        && let Some(row) = imaging_import(conn, id).await?
    {
        set.profile(row.profile_id, RowMode::Share);
        add_imaging_import(set, id, &row);
    }
    if let Some(candidate) = item.candidate_row_id {
        set.candidate_row(candidate);
    }
    set.review_item(item.id);
    Ok(())
}

/// The documents the new version names when `item` is accepted and replaces a stored result: an amended
/// report, or a changed version from the same source. They are locked with the item's own document, before
/// its candidate row. An item of a reviewed file does not name the result; with `search` the results that
/// share its upstream identity are read, more than the accept may choose from.
async fn add_replaced_documents(
    conn: &mut PgConnection,
    set: &mut LockSet,
    item: &ReviewItem,
    decision: Decision<'_>,
    search: bool,
) -> Result<()> {
    if !matches!(decision, Decision::Accept(_)) {
        return Ok(());
    }
    let named = match item.kind.as_str() {
        "amended_report" => &item.payload["old_observation_id"],
        "candidate_row" => &item.payload["supersedes"],
        _ => return Ok(()),
    };
    let replaced = match named.as_str().and_then(|id| Uuid::parse_str(id).ok()) {
        Some(old) => vec![old],
        None if search && item.kind == "candidate_row" => reviewed_candidates(&mut *conn, item).await?,
        None => return Ok(()),
    };
    for old in replaced {
        for document in correction_documents(&mut *conn, old).await? {
            set.document(document, RowMode::KeyShare);
        }
        // the accept follows to the newest version ([`hold_newest_version`])
        let newest = newest_version(&mut *conn, old).await?;
        for document in correction_documents(&mut *conn, newest).await? {
            set.document(document, RowMode::KeyShare);
        }
    }
    Ok(())
}

/// Whether a profile the decision on `item` needs is gone under the locks.
fn decision_lost_profile(held: &Held, item: &ReviewItem, decision: Decision<'_>) -> bool {
    let (family, _) = decision_profiles(item, decision);
    [item.profile_id, family]
        .into_iter()
        .flatten()
        .any(|profile| !held.has_profile(profile))
}

impl LockPlan for ReviewDecision<'_> {
    type Out = Option<LockedDecision>;

    fn gather<'a>(
        &'a mut self,
        conn: &'a mut PgConnection,
        held: Option<&'a Held>,
    ) -> Gathered<'a, Option<LockedDecision>> {
        Box::pin(async move {
            let item = match held {
                None => self.first.clone(),
                Some(_) => match get_item(conn, self.first.id).await? {
                    Some(item) => item,
                    None => return Ok(None),
                },
            };
            // Authorization was checked against the first read. The first locks of an accept also follow a row that
            // the date order moved meanwhile: the route checks the row again, and refuses it when its caller saw
            // the other kind.
            let moved = self.replaced
                && matches!(self.decision, Decision::Accept(_))
                && [&item.kind, &self.first.kind]
                    .iter()
                    .all(|kind| DATE_ORDER_KINDS.contains(&kind.as_str()));
            if item.profile_id != self.first.profile_id || (item.kind != self.first.kind && !moved) {
                return Ok(None);
            }
            let moving = item.kind == "document_identity" && matches!(self.decision, Decision::Accept(_));
            let mut set = LockSet::new();
            let mut change = None;
            match (item.document_id, moving) {
                (Some(document), true) => {
                    let (_, destination) = decision_profiles(&item, self.decision);
                    let state = match self.prelocked {
                        Some(state) => state.clone(),
                        None => {
                            let read = DocumentChange {
                                id: document,
                                destination,
                                with_studies: false,
                            };
                            read.read(conn).await?.1
                        }
                    };
                    set.merge(&state.set);
                    add_decision(conn, &mut set, &item, self.decision, None).await?;
                    change = Some(state);
                }
                (Some(document), false) => {
                    let owner = document_owner(conn, document).await?;
                    add_decision(conn, &mut set, &item, self.decision, owner).await?;
                }
                (None, _) => add_decision(conn, &mut set, &item, self.decision, None).await?,
            }
            if self.replaced {
                add_replaced_documents(conn, &mut set, &item, self.decision, true).await?;
            }
            if let Some(held) = held
                && decision_lost_profile(held, &item, self.decision)
            {
                return Ok(None);
            }
            Ok(Some((set, Some(LockedDecision { item, change }))))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(SOURCE_CHANGED.into())
    }
}

/// Lock a review item and the dependencies a decision might touch, before any other row of the request:
/// for an accept that replaces a result, its documents too. The initial item may have been read to check
/// authorization. Callers must recheck permission against the returned row. For an accept that row can have the
/// other one of `DATE_ORDER_KINDS`, so callers must also refuse a kind that the person did not see.
pub async fn lock_review_item(
    conn: &mut PgConnection,
    hint: ReviewItem,
    decision: Decision<'_>,
) -> Result<Option<ReviewItem>> {
    let mut plan = ReviewDecision {
        first: hint,
        decision,
        prelocked: None,
        replaced: true,
    };
    Ok(lock_planned(conn, &mut plan)
        .await?
        .and_then(|(locked, _)| locked)
        .map(|locked| locked.item))
}

/// The locks of the decision itself, which a route may hold already ([`lock_review_item`]), and an accepted
/// move's locks. `prelocked` is what a route that locked the move itself holds
/// ([`try_lock_document_change`]). It never waits for the documents of a result the accept replaces.
pub async fn lock_decision(
    conn: &mut PgConnection,
    hint: ReviewItem,
    decision: Decision<'_>,
    prelocked: Option<&DocumentState>,
) -> Result<Option<LockedDecision>> {
    let mut plan = ReviewDecision {
        first: hint,
        decision,
        prelocked,
        replaced: false,
    };
    Ok(lock_planned(conn, &mut plan).await?.and_then(|(locked, held)| {
        locked.map(|mut locked| {
            // a move's destination copies are claimed from what this plan's acquisition took
            if let Some(change) = locked.change.as_mut() {
                change.held = held;
            }
            locked
        })
    }))
}

/// Every open candidate of a document that bulk approval may accept, in one set: what a decision on
/// each takes, candidate rows and review items by id. Under the locks it answers those still eligible,
/// in queue order (`created_at`, `id`), the order bulk decides and answers in. The document's owner is
/// read once per pass, and the locked pass decides on the rows its own query read under the locks.
struct BulkCandidates<'k> {
    document: Uuid,
    profile: Uuid,
    min_row_conf: f64,
    /// A date the person picked for the document (#453): a row held only for its dates is eligible too.
    dated: bool,
    keep: &'k (dyn Fn(&ReviewItem) -> bool + Sync),
}

impl LockPlan for BulkCandidates<'_> {
    type Out = Vec<ReviewItem>;

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, held: Option<&'a Held>) -> Gathered<'a, Vec<ReviewItem>> {
        Box::pin(async move {
            let items: Vec<ReviewItem> = sqlx::query_as(
                "select * from review_item where document_id = $1 and kind = 'candidate_row' and status = 'open'
                 and (reasons = '{}' or ($4 and reasons <@ array['date_invalid']::text[]))
                 and coalesce(row_conf, 0) >= $2 and profile_id = $3 order by created_at, id",
            )
            .bind(self.document)
            .bind(self.min_row_conf)
            .bind(self.profile)
            .bind(self.dated)
            .fetch_all(&mut *conn)
            .await?;
            let owner = document_owner(&mut *conn, self.document).await?;
            let mut set = LockSet::new();
            let mut eligible = Vec::new();
            for item in items {
                if !(self.keep)(&item) {
                    continue;
                }
                let decision = Decision::Accept(None);
                if held.is_some_and(|held| decision_lost_profile(held, &item, decision)) {
                    continue;
                }
                add_decision(&mut *conn, &mut set, &item, decision, owner).await?;
                // without the search: it reads the profile's results once per item, and the accept
                // itself never waits for a document it finds later
                add_replaced_documents(&mut *conn, &mut set, &item, decision, false).await?;
                eligible.push(item);
            }
            Ok(Some((set, eligible)))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(SOURCE_CHANGED.into())
    }
}

/// Lock and recheck every eligible candidate that `keep` admits, before any of them is decided. An
/// accept takes locks of its own (a FHIR bundle's version lock, say); a single decision on a later
/// candidate that waits for one of those must not hold a candidate lock bulk still needs.
pub async fn lock_bulk_candidates(
    conn: &mut PgConnection,
    document: Uuid,
    profile: Uuid,
    min_row_conf: f64,
    dated: bool,
    keep: &(dyn Fn(&ReviewItem) -> bool + Sync),
) -> Result<Vec<ReviewItem>> {
    let mut plan = BulkCandidates {
        document,
        profile,
        min_row_conf,
        dated,
        keep,
    };
    Ok(lock_planned(conn, &mut plan)
        .await?
        .map(|(items, _)| items)
        .unwrap_or_default())
}

/// Fetch the hint for a caller that does not need a separate authorization check.
pub(crate) async fn lock_review_decision(
    conn: &mut PgConnection,
    id: Uuid,
    decision: Decision<'_>,
    prelocked: Option<&DocumentState>,
) -> Result<Option<LockedDecision>> {
    match get_item(conn, id).await? {
        Some(hint) => lock_decision(conn, hint, decision, prelocked).await,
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
    let mut set = LockSet::new();
    for &profile in profiles {
        set.profile(profile, RowMode::Share);
    }
    let held = set.acquire(conn).await?;
    Ok(profiles.iter().copied().filter(|p| held.has_profile(*p)).collect())
}

/// An upload's files for one owner: the owner and the profiles of studies its documents report on, the
/// owner's copies of the files (exclusively, so no other document of those files appears or moves in
/// on the owner until the upload commits), and the documents the owner holds for them.
struct UploadFiles<'h> {
    owner: Uuid,
    hashes: &'h [String],
}

impl LockPlan for UploadFiles<'_> {
    type Out = (BTreeSet<Uuid>, LockSet);

    fn gather<'a>(
        &'a mut self,
        conn: &'a mut PgConnection,
        held: Option<&'a Held>,
    ) -> Gathered<'a, (BTreeSet<Uuid>, LockSet)> {
        Box::pin(async move {
            let documents: Vec<Uuid> = sqlx::query_scalar(DOCUMENTS_FOR_FILES)
                .bind(self.owner)
                .bind(self.hashes)
                .fetch_all(&mut *conn)
                .await?;
            let studies: Vec<Uuid> =
                sqlx::query_scalar("select distinct profile_id from imaging_study where report_document_id = any($1)")
                    .bind(&documents)
                    .fetch_all(&mut *conn)
                    .await?;
            let mut set = LockSet::new();
            set.profile(self.owner, RowMode::Share);
            for profile in &studies {
                set.profile(*profile, RowMode::Share);
            }
            for sha in self.hashes {
                set.blob(self.owner, sha, BlobMode::Exclusive);
            }
            for document in documents {
                set.document(document, RowMode::NoKeyUpdate);
            }
            let locked = set.profiles().filter(|p| held.is_none_or(|held| held.has_profile(*p)));
            let locked = locked.collect();
            let out = (locked, set.clone());
            Ok(Some((set, out)))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle("The upload's documents changed repeatedly.".into())
    }
}

/// Fence deletion of the upload owner and the profiles of any studies it may restore. Then lock the
/// owner's copies of the files and the documents it holds for them, in one order, and read them again:
/// a document that moved onto the owner meanwhile is locked too, before anything is written. Filing,
/// reactivating and restoring then wait for no lock, so they keep the request's order. Returns the
/// profiles it locked and the write claim of the owner's copies (`blobs::Claim`), which the upload
/// lands its files under: the claim is part of the plan, after the profiles, never before them.
pub async fn lock_upload_profiles(
    conn: &mut PgConnection,
    owner: Uuid,
    hashes: &[&str],
) -> Result<(BTreeSet<Uuid>, crate::blobs::Claim)> {
    let hashes: BTreeSet<String> = hashes.iter().map(|sha| sha.to_ascii_lowercase()).collect();
    let hashes: Vec<String> = hashes.into_iter().collect();
    let mut plan = UploadFiles { owner, hashes: &hashes };
    let ((locked, _), held) = lock_planned(conn, &mut plan).await?.ok_or_else(|| plan.exhausted())?;
    if !locked.contains(&owner) {
        return Err(Error::NotFound("The upload profile is unavailable.".into()));
    }
    let owner_copies = hashes
        .iter()
        .map(|sha| (crate::blobs::BlobOwner::Profile(owner), sha.as_str()));
    let claim = crate::blobs::Claim::of_held(&held, owner_copies)?;
    Ok((locked, claim))
}

/// Lock the studies to restore after locking every involved profile. A new link to an
/// unlocked profile requires rolling back the upload savepoint and trying again.
pub async fn try_lock_retracted_studies(
    conn: &mut PgConnection,
    document: Uuid,
    profiles: &BTreeSet<Uuid>,
) -> Result<Option<BTreeSet<Uuid>>> {
    // A retraction holds this row exclusively before changing any study.
    LockSet::new()
        .document(document, RowMode::Share)
        .acquire(&mut *conn)
        .await?;
    let row: Option<(Option<Uuid>, String)> = sqlx::query_as("select profile_id, status from document where id = $1")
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
    let studies: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select id, profile_id from imaging_study where report_document_id = $1 and status = 'retracted'
         and starts_with(status_reason, $2) and profile_id = any($3) order by id",
    )
    .bind(document)
    .bind(RETRACTED_WITH_DOCUMENT)
    .bind(&locked_profiles)
    .fetch_all(&mut *conn)
    .await?;
    let mut set = LockSet::new();
    for (study, _) in &studies {
        set.study(*study);
    }
    set.acquire(conn).await?;
    Ok(Some(studies.into_iter().map(|(_, profile)| profile).collect()))
}

/// The profiles that could get back a study retracted with a document: its owner and the profiles of
/// the studies linked to it. Under the locks it answers those that still exist.
struct RetractedStudies(Uuid);

impl LockPlan for RetractedStudies {
    type Out = BTreeSet<Uuid>;

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, held: Option<&'a Held>) -> Gathered<'a, BTreeSet<Uuid>> {
        Box::pin(async move {
            let mut set = LockSet::new();
            if let Some(owner) = document_owner(conn, self.0).await?.flatten() {
                set.profile(owner, RowMode::Share);
            }
            for profile in linked_study_profiles(conn, self.0).await? {
                set.profile(profile, RowMode::Share);
            }
            let locked = set.profiles().filter(|p| held.is_none_or(|held| held.has_profile(*p)));
            let locked = locked.collect();
            Ok(Some((set, locked)))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(format!("the studies linked to document {} changed repeatedly", self.0))
    }
}

pub(crate) async fn lock_retracted_study_profiles(conn: &mut PgConnection, document: Uuid) -> Result<BTreeSet<Uuid>> {
    let mut plan = RetractedStudies(document);
    for _ in 0..MAX_LOCK_ATTEMPTS {
        let mut attempt = conn.begin().await?;
        let locked = match lock_planned(&mut attempt, &mut plan).await? {
            Some((locked, _)) => locked,
            None => BTreeSet::new(),
        };
        if let Some(profiles) = try_lock_retracted_studies(&mut attempt, document, &locked).await? {
            attempt.commit().await?;
            return Ok(profiles);
        }
        attempt.rollback().await?;
    }
    Err(plan.exhausted())
}

type DatasetRow = (String, String, Option<NaiveDate>);

/// A ClinVar comparison of one dataset: its profile and its genome file's current owner, the file
/// and the dataset row.
struct ClinvarDataset {
    dataset: Uuid,
    profile: Uuid,
    document: Option<Uuid>,
}

impl LockPlan for ClinvarDataset {
    type Out = Option<DatasetRow>;

    fn gather<'a>(
        &'a mut self,
        conn: &'a mut PgConnection,
        held: Option<&'a Held>,
    ) -> Gathered<'a, Option<DatasetRow>> {
        Box::pin(async move {
            let mut set = LockSet::new();
            set.profile(self.profile, RowMode::Share);
            if let Some(document) = self.document {
                let Some(owner) = document_owner(conn, document).await? else {
                    return Ok(None);
                };
                if let Some(owner) = owner {
                    set.profile(owner, RowMode::Share);
                }
                set.document(document, RowMode::Share);
            }
            set.dataset(self.dataset);
            let Some(held) = held else {
                return Ok(Some((set, None)));
            };
            if !held.has_profile(self.profile) {
                return Ok(None);
            }
            if let Some(document) = self.document {
                let active: bool = sqlx::query_scalar("select status <> 'retracted' from document where id = $1")
                    .bind(document)
                    .fetch_one(&mut *conn)
                    .await?;
                if !active {
                    return Ok(None);
                }
            }
            let dataset = sqlx::query_as(
                "select status, build, clinvar_compared from genome_dataset
                 where id = $1 and profile_id = $2 and document_id is not distinct from $3",
            )
            .bind(self.dataset)
            .bind(self.profile)
            .bind(self.document)
            .fetch_optional(&mut *conn)
            .await?;
            Ok(Some((set, dataset)))
        })
    }

    fn exhausted(&self) -> Error {
        // Still current, only moving: fail so the job runs again, rather than report it no longer current.
        Error::Lifecycle(format!(
            "the genome file of dataset {} changed profiles repeatedly",
            self.dataset
        ))
    }
}

/// Lock a dataset for comparison. Keep both the dataset profile and the current document owner
/// alive before taking either row lock. None when the dataset is gone or its genome file retracted.
pub async fn lock_clinvar_dataset(
    conn: &mut PgConnection,
    dataset: Uuid,
    profile: Uuid,
    document: Option<Uuid>,
) -> Result<Option<(String, String, Option<NaiveDate>)>> {
    let mut plan = ClinvarDataset {
        dataset,
        profile,
        document,
    };
    Ok(lock_planned(conn, &mut plan).await?.and_then(|(row, _)| row))
}

/// The ClinVar alerts of a person, locked by id. An alert that appears after the locks were taken is in the next
/// attempt's set.
struct ClinvarAlerts(Uuid);

impl LockPlan for ClinvarAlerts {
    type Out = ();

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, _: Option<&'a Held>) -> Gathered<'a, ()> {
        Box::pin(async move {
            let items: Vec<Uuid> = sqlx::query_scalar(
                "select id from review_item where kind = 'genome_reinterpretation' and profile_id = $1",
            )
            .bind(self.0)
            .fetch_all(conn)
            .await?;
            let mut set = LockSet::new();
            for item in items {
                set.review_item(item);
            }
            Ok(Some((set, ())))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle("the ClinVar alerts of a person changed repeatedly".into())
    }
}

/// Lock the ClinVar alerts of a person, open and closed, so no decision on one runs beside the caller, who has locked
/// the person first. The caller reads them after this.
pub async fn lock_clinvar_alerts(conn: &mut PgConnection, profile: Uuid) -> Result<()> {
    lock_planned(conn, &mut ClinvarAlerts(profile)).await?;
    Ok(())
}

/// A source with its current and proposed owners. A key-share lock is enough to hold off profile
/// deletion, and it lets the profile's ordinary writers go on: a disconnect holds these locks through
/// the vendor's revocation request.
struct SourceChange {
    id: Uuid,
    destination: Option<Uuid>,
    deleting: bool,
}

impl LockPlan for SourceChange {
    type Out = ();

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, _: Option<&'a Held>) -> Gathered<'a, ()> {
        Box::pin(async move {
            // Deleted, before or while this waited: gone.
            let Some(owner): Option<Option<Uuid>> = sqlx::query_scalar("select profile_id from source where id = $1")
                .bind(self.id)
                .fetch_optional(conn)
                .await?
            else {
                return Ok(None);
            };
            let mut set = LockSet::new();
            for profile in [owner, self.destination].into_iter().flatten() {
                set.profile(profile, RowMode::KeyShare);
            }
            set.source(
                self.id,
                if self.deleting {
                    RowMode::Update
                } else {
                    RowMode::NoKeyUpdate
                },
            );
            Ok(Some((set, ())))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(format!("source {} changed profiles repeatedly", self.id))
    }
}

/// Keep a source's current and proposed owners alive before taking its row lock. False when the
/// source is gone.
pub(crate) async fn lock_source_for_review(
    conn: &mut PgConnection,
    id: Uuid,
    destination: Option<Uuid>,
    deleting: bool,
) -> Result<bool> {
    let mut plan = SourceChange {
        id,
        destination,
        deleting,
    };
    Ok(lock_planned(conn, &mut plan).await?.is_some())
}

/// A connector's profile in `profile_mode`, then its source row in `source_mode`, in the lock order:
/// profile deletion locks the profile first and then reaches the source through its foreign key, so a
/// pull that held the source while it waited for the profile would wait in a cycle with it. False when
/// the profile is gone. The caller checks the source still belongs to the profile, under these locks.
pub async fn lock_connector_source(
    conn: &mut PgConnection,
    profile: Uuid,
    profile_mode: RowMode,
    source: Uuid,
    source_mode: RowMode,
) -> Result<bool> {
    let held = LockSet::new()
        .profile(profile, profile_mode)
        .source(source, source_mode)
        .acquire(conn)
        .await?;
    Ok(held.has_profile(profile))
}

/// Keep the profile alive before taking the shared lock on its copy of an upload.
pub async fn lock_blob_for_upload(conn: &mut PgConnection, profile: Uuid, sha: &str) -> Result<()> {
    let held = LockSet::new()
        .profile(profile, RowMode::Share)
        .blob(profile, sha, BlobMode::Shared)
        .acquire(conn)
        .await?;
    if !held.has_profile(profile) {
        return Err(Error::NotFound("The upload profile is unavailable.".into()));
    }
    Ok(())
}

/// A queued MCP change and its profile, in the write mode MCP mutations need.
struct McpChange {
    id: Uuid,
    profile: Option<Uuid>,
}

impl LockPlan for McpChange {
    type Out = Option<ReviewItem>;

    fn gather<'a>(
        &'a mut self,
        conn: &'a mut PgConnection,
        held: Option<&'a Held>,
    ) -> Gathered<'a, Option<ReviewItem>> {
        Box::pin(async move {
            let Some(item) = get_item(conn, self.id)
                .await?
                .filter(|item| item.kind == MCP_CHANGE_KIND)
            else {
                return Ok(None);
            };
            let Some(profile) = item.profile_id else {
                return Ok(None);
            };
            if held.is_some_and(|held| !held.has_profile(profile)) || self.profile.is_some_and(|first| first != profile)
            {
                return Ok(None);
            }
            self.profile = Some(profile);
            let mut set = LockSet::new();
            set.profile(profile, RowMode::NoKeyUpdate);
            Ok(Some((set, Some(item))))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(SOURCE_CHANGED.into())
    }
}

/// Use the write mode needed by MCP mutations before validating a queued change.
pub async fn lock_mcp_change_profile(conn: &mut PgConnection, id: Uuid) -> Result<Option<ReviewItem>> {
    let mut plan = McpChange { id, profile: None };
    Ok(lock_planned(conn, &mut plan).await?.and_then(|(item, _)| item))
}

/// A proposal writes labels only on its own profile, which the caller locked for writing.
pub async fn lock_mcp_change_documents(
    conn: &mut PgConnection,
    profile: Uuid,
    documents: &BTreeSet<Uuid>,
) -> Result<()> {
    let mut set = LockSet::new();
    for &document in documents {
        set.document(document, RowMode::Share);
    }
    set.acquire(&mut *conn).await?;
    for &document in documents {
        if document_owner(&mut *conn, document).await? != Some(Some(profile)) {
            return Err(Error::Lifecycle(SOURCE_CHANGED.into()));
        }
    }
    Ok(())
}

/// The documents a correction of `observation` names in the version it stores: the one the result came
/// from and those that cite it. The insert checks them, and that check waits for a move or a retraction
/// of the document, which in turn waits for the result to withdraw it. So a correction takes them before
/// the result's row (step 3 before step 9); one that waited then reads the row as the move left it.
pub async fn lock_correction_documents(conn: &mut PgConnection, observation: Uuid) -> Result<()> {
    let mut set = LockSet::new();
    for document in correction_documents(&mut *conn, observation).await? {
        set.document(document, RowMode::KeyShare);
    }
    set.acquire(conn).await?;
    Ok(())
}

/// The documents the next version of `observation` names: every path that replaces a result reads them here.
async fn correction_documents(conn: &mut PgConnection, observation: Uuid) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select document_id from observation where id = $1 and document_id is not null \
         union select document_id from observation_link where observation_id = $1 and document_id is not null",
    )
    .bind(observation)
    .fetch_all(conn)
    .await?)
}

/// Hold the document `named` before a document names it, as an earlier edition or a near copy. An import learns it only
/// after it holds its own document. A move or a retraction of `named` can hold that one and wait for the import's
/// document, which cites its results (#632). So this never waits: it fails with [`Error::DocumentBusy`], and the job runs
/// again.
pub async fn hold_named_document(conn: &mut PgConnection, named: Uuid) -> Result<()> {
    // a caller outside a transaction gets one here: its update then waits as any single statement does
    let mut held = conn.begin().await?;
    share_documents_now(&mut held, &[named]).await.map_err(document_busy)?;
    held.commit().await?;
    Ok(())
}

/// Hold the documents that `document` names already, as [`hold_named_document`] does, before an import changes the row
/// of `document`. The import changes it more than once, and from the second time on PostgreSQL checks these names again,
/// although they stay the same. That check would wait.
pub async fn hold_names_of_document(conn: &mut PgConnection, document: Uuid) -> Result<()> {
    let named = named_documents(&mut *conn, &[document]).await?;
    share_documents_now(conn, &named).await.map_err(document_busy)
}

/// Tells a document that another transaction holds from every other lock that an import did not get.
fn document_busy(e: Error) -> Error {
    match e {
        Error::Db(sqlx::Error::Database(d)) if d.code().as_deref() == Some("55P03") => {
            Error::DocumentBusy(sqlx::Error::Database(d))
        }
        other => other,
    }
}

/// The documents outside `documents` that one of them names, as an earlier edition or a near copy.
async fn named_documents(conn: &mut PgConnection, documents: &[Uuid]) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select distinct named from document d, lateral (values (d.supersedes_document), (d.near_duplicate_of)) n (named) \
         where d.id = any($1) and named is not null and named <> all($1)",
    )
    .bind(documents)
    .fetch_all(conn)
    .await?)
}

/// Hold the result an accept is about to replace, then every document its new version names. The request
/// locked those documents first ([`lock_review_item`], [`lock_bulk_candidates`]), so this takes nothing new,
/// unless a source was linked to the result since or only now it is known which result is replaced. The
/// request holds its candidate row and the result by then, so it never waits for such a document: a
/// change of it that waits for the result would close a cycle. It fails with `lock_not_available` instead,
/// which a route answers as busy, to be sent again. No source can be linked while the result is held.
pub async fn hold_replaced_result(conn: &mut PgConnection, observation: Uuid) -> Result<()> {
    sqlx::query("select 1 from observation where id = $1 for update")
        .bind(observation)
        .execute(&mut *conn)
        .await?;
    let documents = correction_documents(&mut *conn, observation).await?;
    share_documents_now(conn, &documents).await
}

/// The last version of the stored result `named`, whatever its status. A version has one successor at most. `named`
/// itself when it has none, or is gone.
async fn newest_version(conn: &mut PgConnection, named: Uuid) -> Result<Uuid> {
    Ok(sqlx::query_scalar(
        "with recursive line (id, depth) as ( \
           select $1::uuid, 0 \
           union all select o.id, line.depth + 1 from line join observation o on o.supersedes = line.id) \
         select id from line order by depth desc limit 1",
    )
    .bind(named)
    .fetch_one(conn)
    .await?)
}

/// Hold the newest version of the stored result `named` as [`hold_replaced_result`] does, and return it. A version
/// can be stored while this waits for the one before it: that wait is given up with its lock, so the request never
/// holds one version while it waits for the next. Until the request ends no other version can follow the held one.
///
/// Call it after [`lock_review_item`], and check the reader's rights again after it: the newest version can be one
/// that they may not read.
pub async fn hold_newest_version(conn: &mut PgConnection, named: Uuid) -> Result<Uuid> {
    for _ in 0..MAX_LOCK_ATTEMPTS {
        let newest = newest_version(&mut *conn, named).await?;
        let mut attempt = conn.begin().await?;
        hold_replaced_result(&mut attempt, newest).await?;
        // a new statement, so it sees what was committed during the wait
        if newest_version(&mut attempt, newest).await? == newest {
            attempt.commit().await?;
            return Ok(newest);
        }
        attempt.rollback().await?;
    }
    Err(Error::Lifecycle(SOURCE_CHANGED.into()))
}

/// The profiles and documents of the current lab results a re-derivation reads.
struct RederivedResults<'p> {
    /// None reads every profile.
    profiles: Option<&'p [Uuid]>,
}

impl LockPlan for RederivedResults<'_> {
    type Out = LockSet;

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, _: Option<&'a Held>) -> Gathered<'a, LockSet> {
        Box::pin(async move {
            let rows: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
                "with result as (select id, profile_id, document_id from observation \
                   where status = 'current' and superseded_at is null and category = 'laboratory' \
                   and ($1::uuid[] is null or profile_id = any($1))) \
                 select profile_id, document_id from result \
                 union select r.profile_id, l.document_id from result r \
                 join observation_link l on l.observation_id = r.id",
            )
            .bind(self.profiles)
            .fetch_all(conn)
            .await?;
            let mut set = LockSet::new();
            for &profile in self.profiles.unwrap_or_default() {
                set.profile(profile, RowMode::KeyShare);
            }
            for (profile, document) in rows {
                set.profile(profile, RowMode::KeyShare);
                if let Some(document) = document {
                    set.document(document, RowMode::KeyShare);
                }
            }
            Ok(Some((set.clone(), set)))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(RESULTS_ARRIVED.into())
    }
}

/// Lock what a re-derivation of `profiles` (every profile when none) names in the results it stores:
/// their profiles, then the documents they came from and those that cite them. The insert checks each
/// one, and that check waits for a move of the document or a deletion of the profile, which in turn
/// waits for the result. So a re-derivation takes them before any result (steps 1 and 3 before step 9).
/// Returns the set it holds. A result stored later can name a profile or a document outside it, and the
/// caller must not replace that result ([`RESULTS_ARRIVED`]).
pub async fn lock_rederived_documents(conn: &mut PgConnection, profiles: Option<&[Uuid]>) -> Result<LockSet> {
    let mut plan = RederivedResults { profiles };
    Ok(lock_planned(conn, &mut plan)
        .await?
        .map(|(set, _)| set)
        .unwrap_or_default())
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
    LockSet::new().review_item(hint.id).acquire(&mut *conn).await?;
    let item: ReviewItem = sqlx::query_as("select * from review_item where id = $1 and kind = $2")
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

/// A duplicate check before filing reviewed bytes: the profile's copy exclusively, then the document
/// it holds for them, which no other upload can create while the lock is held, with the documents that one names.
struct UploadDuplicate<'d> {
    profile: Uuid,
    digest: &'d [u8],
    sha: &'d str,
}

impl LockPlan for UploadDuplicate<'_> {
    type Out = (Option<Uuid>, LockSet);

    fn gather<'a>(
        &'a mut self,
        conn: &'a mut PgConnection,
        _: Option<&'a Held>,
    ) -> Gathered<'a, (Option<Uuid>, LockSet)> {
        Box::pin(async move {
            let existing: Option<Uuid> = crate::documents::find_by_blob(
                &mut *conn,
                None,
                Some(self.profile),
                self.digest,
                crate::documents::DocumentFamily::Ordinary,
            )
            .await?
            .map(|d| d.id);
            let mut set = LockSet::new();
            set.blob(self.profile, self.sha, BlobMode::Exclusive);
            if let Some(id) = existing {
                set.document(id, RowMode::Update);
                // the approval changes that row more than once, as a move does ([`DocumentChange`])
                for document in named_documents(conn, &[id]).await? {
                    set.document(document, RowMode::KeyShare);
                }
            }
            let out = (existing, set.clone());
            Ok(Some((set, out)))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle(SOURCE_CHANGED.into())
    }
}

/// With the profile held, lock the blob before checking for a duplicate. The exclusive
/// lock keeps another upload from creating a duplicate between this check and dispatch. Returns the
/// duplicate, and the write claim of the profile's copy that the lock is (`blobs::Claim`).
pub async fn lock_upload_duplicate(
    conn: &mut PgConnection,
    profile: Uuid,
    digest: &[u8],
    sha: &str,
) -> Result<(Option<Uuid>, crate::blobs::Claim)> {
    let mut plan = UploadDuplicate { profile, digest, sha };
    let ((existing, _), held) = lock_planned(conn, &mut plan).await?.ok_or_else(|| plan.exhausted())?;
    let claim = crate::blobs::Claim::of_held(&held, [(crate::blobs::BlobOwner::Profile(profile), sha)])?;
    Ok((existing, claim))
}
