//! Which open review items a reader is shown: the one rule behind REST `GET /api/review`, its `open`
//! total and `open_by_kind`, `review_open` on `/api/me` and the dashboard, a document's `open_review`, and MCP
//! get_health_status `review_open`, so no count holds an item the list hides, and behind the waiting rows
//! of MCP list_pending_documents ([`shown_held_rows`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ownhealth_auth::household::can_manage;
use ownhealth_core::Result;
use ownhealth_core::access::Permission;
use ownhealth_core::cycle_reach::ReviewBatch;
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_genome::clinvar::{ALERT_KIND, alert_shown, leave_out_hidden_alerts, minors_among};
use serde_json::{Map, Value};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::envelope::truthy;

/// A sync-gap alert's kind.
pub const SOURCE_GAP: &str = "source_gap";

/// The PDF and image import job; its payload names its document.
pub const PDF_JOB: &str = "import.pdf";

/// The item a re-derivation lists what it changed in ([`ownhealth_normalize::rederive`]).
pub const REDERIVE_DIFF: &str = "rederive_diff";

/// The item that names an earlier document this one is probably the same as (`dedup::flag_near_duplicate`).
const NEAR_DUPLICATE: &str = "near_duplicate";

/// Who may read a job's filename and error: the one rule behind `GET /api/jobs` and a failed job's
/// review item ([`visible`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobReader {
    /// Anyone with a grant on the job's profile.
    Profile,
    /// This scope on the job's profile.
    Scope(&'static str),
    /// The scope its document needs, on the profile the document is on now; the caller looks it up.
    Document,
    /// Nobody: a PDF job that names no document.
    Nobody,
}

/// [`JobReader`] of a job of `kind`, which names a document or not: a wearables import
/// (`ownhealth_devices::WEARABLE_JOBS`) needs read:wearables and a DICOM import read:records; a PDF
/// job or a structured import (`ownhealth_ingest_structured::DOCUMENT_IMPORT_JOBS`) that names its
/// document follows that document; a structured import before its document exists needs read:records,
/// and a PDF job with no document shows to nobody. Any other job shows to the profile's readers.
pub fn job_reader(kind: &str, names_document: bool) -> JobReader {
    let structured = ownhealth_ingest_structured::DOCUMENT_IMPORT_JOBS.contains(&kind);
    if ownhealth_devices::WEARABLE_JOBS.contains(&kind) {
        JobReader::Scope("read:wearables")
    } else if kind == ownhealth_imaging::import::JOB {
        JobReader::Scope("read:records")
    } else if (kind == PDF_JOB || structured) && names_document {
        JobReader::Document
    } else if structured {
        JobReader::Scope("read:records")
    } else if kind == PDF_JOB {
        JobReader::Nobody
    } else {
        JobReader::Profile
    }
}

fn obs_scope(category: Option<&str>) -> &'static str {
    match category {
        Some("vital-signs" | "survey" | "exam") => "read:vitals",
        Some("activity") => "read:wearables",
        _ => "read:labs",
    }
}

fn is_truthy(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

/// Whether a held payload (a held `observation`, `record` or relative `member`) is sensitive: labels
/// of its own, or a relative's generic restriction. The one rule for a held payload; SQL keeps it in
/// `oh_held_is_sensitive` (#328 review round 4: a check of the labels alone showed a restricted
/// relative).
fn held_sensitive(held: &Map<String, Value>) -> bool {
    is_truthy(held.get("sensitivity")) || is_truthy(held.get("restricted"))
}

/// A held payload carries the values it would write: show it only to someone whose scopes would
/// show the committed fact (its category scope, and read:sensitive for a sensitive one). A held
/// imaging study names the patient and the study, which the timeline and the viewer show only with
/// read:records, and a proposed relative is family history, which needs read:records too. A sync-gap
/// alert names the device's vendor, and a dismissal closes it for the whole household, so it shows
/// only to who manages the profile and its connections, as the Connections screen does. A FHIR
/// resource a file import held unmapped carries the whole resource ([`resource_shows`]).
pub fn visible(item: &ReviewItem, perm: &Permission) -> bool {
    if item.kind == ownhealth_core::review::MCP_CHANGE_KIND {
        return ownhealth_core::review::shows_mcp_change(item, perm);
    }
    if item.kind == SOURCE_GAP && !can_manage(perm) {
        return false;
    }
    // a silent push feed (`ownhealth_core::feeds`): a person who manages it is told, a token needs its scope
    let feed = item.kind == SOURCE_GAP && item.payload.get("feed").is_some();
    if feed && perm.is_token() && !perm.has("read:wearables") {
        return false;
    }
    if item.kind == ownhealth_imaging::import::REVIEW_KIND && !perm.has("read:records") {
        return false;
    }
    // a failed import's error can name the upload and count what it read, as its job details do: it
    // shows on the terms `GET /api/jobs` shows that job's error ([`job_reader`]). A job that names a
    // document is shown, and the review list leaves out its error unless the reader may read that
    // document where it is now (`hide_unread_document`).
    if item.kind == "job_failed"
        && let Some(job) = item.payload.get("kind").and_then(Value::as_str)
    {
        match job_reader(job, item.document_id.is_some()) {
            JobReader::Profile | JobReader::Document => {}
            JobReader::Scope(scope) if perm.has(scope) => {}
            JobReader::Scope(_) | JobReader::Nobody => return false,
        }
    }
    // a relative from a family tree file: the family list shows relatives only with read:records
    if item.kind == ownhealth_core::gedcom::KIND && !perm.has("read:records") {
        return false;
    }
    let empty = Map::new();
    let p = item.payload.as_object().unwrap_or(&empty);
    let mut observations: Vec<&Map<String, Value>> = Vec::new();
    if let Some(Value::Object(o)) = p.get("observation") {
        observations.push(o);
    }
    if let Some(Value::Array(rows)) = p.get("rows") {
        observations.extend(
            rows.iter()
                .filter_map(|r| r.get("observation"))
                .filter_map(Value::as_object),
        );
    }
    if let Some(resource) = p.get("resource").filter(|r| r.is_object())
        && !resource_shows(resource, perm)
    {
        return false;
    }
    // a FHIR import's held record, or a held relative (`member`), which the family list shows only
    // with read:records, and a sensitive one (labels, or a relative's restriction) only with
    // read:sensitive too
    for held in ["record", "member"] {
        if let Some(held) = p.get(held).and_then(Value::as_object)
            && (!perm.has("read:records") || (held_sensitive(held) && !perm.may_read_sensitive("read:records")))
        {
            return false;
        }
    }
    observations.iter().all(|o| {
        let category = o.get("category").and_then(Value::as_str).filter(|c| !c.is_empty());
        let scope = obs_scope(category);
        perm.has(scope) && (!held_sensitive(o) || perm.may_read_sensitive(scope))
    })
}

/// A held FHIR resource (`fhir_unmapped` from a file: the item holds the `resource` as received) shows
/// on the terms of the fact it would be: an Observation with the scope ([`obs_scope`]) of the one
/// category the importer gives it (`mapping::observation_category`: the first category whose first
/// code it reads, `social-history` as a survey, `imaging` and `procedure` as exams, else laboratory);
/// any other type with read:records; and with read:sensitive too when a security label or a
/// social-history code makes it sensitive, or a relative carries the generic restriction
/// ([`mapping::is_sensitive`]).
fn resource_shows(resource: &Value, perm: &Permission) -> bool {
    use ownhealth_ingest_structured::fhir::mapping;
    let scope = if resource.get("resourceType").and_then(Value::as_str) == Some("Observation") {
        obs_scope(Some(mapping::observation_category(resource)))
    } else {
        "read:records"
    };
    perm.has(scope) && (!mapping::is_sensitive(resource) || perm.may_read_sensitive(scope))
}

/// A pull's grouped item carries no values: it points at the bundle that holds them. It shows to
/// whoever can open that bundle, so its link never answers 403.
pub async fn opens_document(conn: &mut PgConnection, item: &ReviewItem, perm: &Permission) -> Result<bool> {
    opens_review_documents(conn, item, perm, true).await
}

/// Reads and approval retries may show the receipt of a successful shared evidence detach.
pub async fn opens_review_documents(
    conn: &mut PgConnection,
    item: &ReviewItem,
    perm: &Permission,
    allow_detach_receipt: bool,
) -> Result<bool> {
    if !shows_cycle_traces(&mut *conn, item, perm).await? {
        return Ok(false);
    }
    opens_documents_of(conn, item, perm, allow_detach_receipt).await
}

/// [`opens_review_documents`] once the item's cycle traces are known to show.
async fn opens_documents_of(
    conn: &mut PgConnection,
    item: &ReviewItem,
    perm: &Permission,
    allow_detach_receipt: bool,
) -> Result<bool> {
    // Import proposals keep a snapshot for display. A label added to the linked
    // course after queuing must still hide both the proposal and its count.
    if item.payload["projection"] == "health_log"
        && let Some(id) = item.payload["supersedes"].as_str()
    {
        let Some(spec) = item.payload["record_kind"]
            .as_str()
            .and_then(ownhealth_core::health_log::kind)
        else {
            return Ok(false);
        };
        let Ok(id) = id.parse() else { return Ok(false) };
        return Ok(ownhealth_core::health_log::get(
            conn,
            spec,
            perm.profile.id,
            id,
            perm.may_read_sensitive("read:records"),
        )
        .await?
        .is_some());
    }
    if item.payload["projection"] == "record"
        && let Some(old) = item.payload["supersedes"].as_str()
        && !replaced_record_shows(&mut *conn, item, perm, old).await?
    {
        return Ok(false);
    }
    match (item.kind.as_str(), item.document_id) {
        (ownhealth_core::review::MCP_CHANGE_KIND, _) => {
            let perm = perm.own_only();
            let label = item
                .payload
                .pointer("/draft/fields/label_document_id")
                .and_then(Value::as_str);
            let documents = item.context_documents.as_deref().unwrap_or_default();
            if let Some(label) = label
                && documents.is_empty()
            {
                // Older drafts stored full-identity UUIDs directly. An opaque label without
                // resolved context cannot be checked here.
                let Ok(id) = Uuid::parse_str(label) else {
                    return Ok(false);
                };
                if !crate::tools::records::document_visible(conn, &perm, id).await? {
                    return Ok(false);
                }
            }
            for &doc in documents {
                if !crate::tools::records::document_visible(conn, &perm, doc).await? {
                    return Ok(false);
                }
            }
            let sources = item.context_src_ids.as_deref().unwrap_or_default();
            if !crate::tools::change::review_sources_visible(&mut *conn, &perm, sources).await?
                || !crate::tools::change::review_record_sources_visible(&mut *conn, &perm, &item.payload).await?
            {
                return Ok(false);
            }
            let Ok(change) = serde_json::from_value::<ownhealth_core::review::McpChange>(item.payload.clone()) else {
                return Ok(false);
            };
            crate::tools::change::review_documents_open(conn, &perm, item, &change, allow_detach_receipt).await
        }
        ("fhir_unmapped_summary", Some(doc)) => ownhealth_core::documents::file_opens(conn, perm, doc).await,
        // a shared-relative item carries what its file says: it shows only while that file opens to
        // the reader's own grant where the item was made (#305 review, finding 1)
        (kind, _) if ownhealth_core::family::intake::is_family_kind(kind) => {
            ownhealth_core::family::intake::item_opens(conn, item, perm).await
        }
        // a relative a file import held on the local path: the same live file check (round 2,
        // finding 2)
        ("fhir_unmapped", _) => ownhealth_core::family::intake::held_relative_opens(conn, item, perm).await,
        (REDERIVE_DIFF, _) => rederive_shows(conn, item, perm).await,
        // an alert about a result the minor rule keeps back would say that there is one (#561)
        (ALERT_KIND, _) => Ok(alert_shown(conn, item, &perm.profile).await?.is_some()),
        // it says that the document reads like an earlier one, so each tells what the other holds: it shows
        // only to who may open both files, as the full export leaves it out too (issue 560)
        (NEAR_DUPLICATE, document) => match (document, item.ref_id) {
            (Some(document), Some(earlier)) => {
                let both = [document, earlier];
                let open = ownhealth_core::documents::files_open(conn, perm, &both).await?;
                Ok(both.iter().all(|id| open.contains(id)))
            }
            _ => Ok(false),
        },
        _ => match replaced_result(item) {
            Some(old) => ownhealth_normalize::observations_readable(conn, perm, &[old]).await,
            None => Ok(true),
        },
    }
}

/// The stored result an item would replace: the one of the earlier report (`amended_report`, which also
/// holds its printed value), or the earlier version of a FHIR result. The item shows only to a reader of that
/// result, as it tells of it and accepting it changes it (issue 551): the held result itself may carry no label when
/// the stored one does, and may be of another category. A changed value that the date order moved to another day
/// replaces nothing any more, and still shows only to a reader of the result it was read as an edition of (#647).
pub fn replaced_result(item: &ReviewItem) -> Option<Uuid> {
    let fields: &[&str] = match item.kind.as_str() {
        "amended_report" => &["old_observation_id"],
        "candidate_row" => &["supersedes", review::MOVED_FROM],
        _ => return None,
    };
    let mut named = fields.iter().filter_map(|field| item.payload[*field].as_str());
    named.find_map(|id| Uuid::parse_str(id).ok())
}

/// Whether a held record that would replace the record `old` shows to `perm`: only to a reader of that record in
/// its later versions too, by the rule results follow (issue 551). The update may carry no label when the stored
/// record does, and it tells what that record is about.
async fn replaced_record_shows(
    conn: &mut PgConnection,
    item: &ReviewItem,
    perm: &Permission,
    old: &str,
) -> Result<bool> {
    if perm.may_read_sensitive("read:records") {
        return Ok(true);
    }
    let table = item.payload["record_kind"]
        .as_str()
        .and_then(|kind| ownhealth_core::records::table_of(kind).ok());
    let (Some(table), Ok(old)) = (table, Uuid::parse_str(old)) else {
        return Ok(false);
    };
    let labels: Vec<Vec<String>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "with recursive version as ( \
           select id, sensitivity from {table} where id = $1 and profile_id = $2 \
           union select t.id, t.sensitivity from {table} t join version v on t.supersedes = v.id) \
         select sensitivity from version"
    )))
    .bind(old)
    .bind(perm.profile.id)
    .fetch_all(conn)
    .await?;
    Ok(!labels.is_empty() && labels.iter().all(Vec::is_empty))
}

/// Whether a re-derivation's item shows to `perm` (issue 432). A reader without read:sensitive for
/// lab results is shown no entry that names a version it may not read (a sensitive one) or reads
/// unassessed (one a band for pregnancy could judge, [`ownhealth_normalize::pregnancy_band_could_judge`]).
/// An item of them alone has nothing to show that reader: it shows only while one of its entries
/// does. A pregnancy never causes one (issue 517). An entry that names no result shows, as before.
/// The rule reads only the
/// rows' printed range, basis and labels and the profile's sex, never a pregnancy, so the list,
/// every count and every decision ask it alike, whether or not a pregnancy is recorded.
async fn rederive_shows(conn: &mut PgConnection, item: &ReviewItem, perm: &Permission) -> Result<bool> {
    if perm.may_read_sensitive("read:labs") {
        return Ok(true);
    }
    let entries: Vec<Vec<Uuid>> = ["rows", "held"]
        .into_iter()
        .filter_map(|key| item.payload.get(key).and_then(Value::as_array))
        .flatten()
        .map(|entry| {
            ["new", "old"]
                .into_iter()
                .filter_map(|key| entry.get(key).and_then(Value::as_str))
                .filter_map(|id| Uuid::parse_str(id).ok())
                .collect()
        })
        .collect();
    if entries.is_empty() || entries.iter().any(Vec::is_empty) {
        return Ok(true);
    }
    let ids: Vec<Uuid> = entries.iter().flatten().copied().collect();
    let rows: Vec<RederivedRow> = sqlx::query_as(
        "select id, sensitivity <> '{}' as is_sensitive, printed_ref_range, ref_basis \
         from observation where profile_id = $1 and id = any($2)",
    )
    .bind(perm.profile.id)
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    let unread: HashSet<Uuid> = rows
        .into_iter()
        .filter(|row| {
            ownhealth_normalize::rederive_row_withheld(
                perm,
                row.is_sensitive,
                row.printed_ref_range.as_deref(),
                row.ref_basis.as_deref(),
            )
        })
        .map(|row| row.id)
        .collect();
    Ok(!entries.iter().all(|named| named.iter().any(|id| unread.contains(id))))
}

/// What [`rederive_shows`] reads of a result an entry names.
#[derive(sqlx::FromRow)]
struct RederivedRow {
    id: Uuid,
    is_sensitive: bool,
    printed_ref_range: Option<String>,
    ref_basis: Option<sqlx::types::Json<ownhealth_normalize::RefBasis>>,
}

/// An item that names the cycle history outside the ids its agent read shows only to who reads that
/// history on its profile ([`ownhealth_core::cycle_reach::review_item`]): the list, every count and
/// every decision ask it here, before any other rule.
async fn shows_cycle_traces(conn: &mut PgConnection, item: &ReviewItem, perm: &Permission) -> Result<bool> {
    shows_cycle_traces_in(conn, item, perm, &ReviewBatch::default()).await
}

/// [`shows_cycle_traces`] from the cycle ids of the batch the item came in.
async fn shows_cycle_traces_in(
    conn: &mut PgConnection,
    item: &ReviewItem,
    perm: &Permission,
    batch: &ReviewBatch,
) -> Result<bool> {
    let reads = ownhealth_core::cycle_reach::reads(perm);
    Ok(batch.review_item(conn, reads, item).await?.is_some())
}

/// [`opens_document`] for an item of a [`Scan`] batch whose cycle ids `batch` holds, so a list page
/// decides its items without a query each. A ClinVar alert in such a batch shows: [`Scan::next`] left out the others.
pub async fn opens_document_in(
    conn: &mut PgConnection,
    item: &ReviewItem,
    perm: &Permission,
    batch: &ReviewBatch,
) -> Result<bool> {
    if !shows_cycle_traces_in(&mut *conn, item, perm, batch).await? {
        return Ok(false);
    }
    if item.kind == ALERT_KIND {
        return Ok(true);
    }
    opens_documents_of(conn, item, perm, true).await
}

/// What one count has decided so far: [`opens_document`] once per document and profile (many grouped
/// items of one bundle cost one lookup), and the cycle ids of the scan batch it walks.
#[derive(Default)]
struct Opens {
    documents: HashMap<(Uuid, Uuid), bool>,
    batch: ReviewBatch,
}

/// [`opens_document`] for an item of a batch without the ClinVar alerts that do not show ([`leave_out_hidden_alerts`]):
/// the alerts that are left ask nothing more, however many there are (#602).
async fn opens_document_once(
    conn: &mut PgConnection,
    item: &ReviewItem,
    perm: &Permission,
    decided: &mut Opens,
) -> Result<bool> {
    if !shows_cycle_traces_in(&mut *conn, item, perm, &decided.batch).await? {
        return Ok(false);
    }
    if item.kind == ownhealth_core::review::MCP_CHANGE_KIND
        || item.kind == "fhir_unmapped"
        || item.kind == REDERIVE_DIFF
        || item.kind == NEAR_DUPLICATE
        || item.payload["projection"] == "health_log"
        || replaced_result(item).is_some()
        || ownhealth_core::family::intake::is_family_kind(&item.kind)
    {
        return opens_documents_of(conn, item, perm, true).await;
    }
    let Some(doc) = item.document_id.filter(|_| item.kind == "fhir_unmapped_summary") else {
        return Ok(true);
    };
    if let Some(opens) = decided.documents.get(&(perm.profile.id, doc)) {
        return Ok(*opens);
    }
    let opens = opens_documents_of(conn, item, perm, true).await?;
    decided.documents.insert((perm.profile.id, doc), opens);
    Ok(opens)
}

/// Whether item `i` of the profile of `perm` counts for the caller, as the list shows it. A count that
/// holds an item only emergency access shows reads through that access, so it records the use as the
/// list does; an item the caller's own grant shows records none.
async fn shown_on(conn: &mut PgConnection, i: &ReviewItem, perm: &Permission, decided: &mut Opens) -> Result<bool> {
    let show = visible(i, perm) && opens_document_once(&mut *conn, i, perm, decided).await?;
    if show {
        if i.kind == ownhealth_imaging::import::REVIEW_KIND {
            perm.record_read(&["read:records"]);
        }
        if !visible(i, &perm.own_only()) {
            perm.read_scopes();
        }
        record_replaced_read(conn, i, perm).await?;
    }
    Ok(show)
}

/// Records the use of emergency access when only that shows the reader an item for the result it would
/// replace ([`replaced_result`]).
pub async fn record_replaced_read(conn: &mut PgConnection, item: &ReviewItem, perm: &Permission) -> Result<()> {
    if perm.emergency.is_some()
        && let Some(old) = replaced_result(item)
        && !ownhealth_normalize::observations_readable(conn, &perm.own_only(), &[old]).await?
    {
        perm.read_scopes();
    }
    Ok(())
}

/// `review_open` on the dashboard and in MCP get_health_status: what the list for this one profile
/// shows the caller, the household's own items included. A reader who cannot review there is shown
/// none.
pub async fn count_shown_on_profile(conn: &mut PgConnection, perm: &Permission) -> Result<i64> {
    if !perm.can("review") {
        return Ok(0);
    }
    count_shown(conn, perm.profile.household_id, &[perm]).await
}

/// `open_review` of documents on the profile of `perm`, per document: the open items of the document
/// that the review list shows the caller, the household's own included. A reader who cannot review
/// there is shown none, so the count never holds an item the list hides (a sensitive held value
/// without read:sensitive, say).
pub async fn shown_per_document(
    conn: &mut PgConnection,
    perm: &Permission,
    documents: &[Uuid],
) -> Result<HashMap<Uuid, i64>> {
    let mut shown = HashMap::new();
    let mut decided = Opens::default();
    if !perm.can("review") || documents.is_empty() {
        return Ok(shown);
    }
    let minors = minors_among(&mut *conn, &[perm.profile.id]).await?;
    let mut items: Vec<ReviewItem> = sqlx::query_as(
        "select * from review_item where status = 'open' and document_id = any($1) and household_id = $2 \
         and (profile_id = $3 or profile_id is null) and (kind <> $4 or $5 = \
           exists (select 1 from clinvar_alert a where a.item_id = review_item.id and a.minor))",
    )
    .bind(documents)
    .bind(perm.profile.household_id)
    .bind(perm.profile.id)
    .bind(ALERT_KIND)
    .bind(!minors.is_empty())
    .fetch_all(&mut *conn)
    .await?;
    leave_out_hidden_alerts(&mut *conn, &mut items, &minors).await?;
    decided.batch = ReviewBatch::read(&mut *conn, &items).await?;
    for i in &items {
        let show = match i.profile_id {
            // the list takes a held study or a sync alert only on a profile it names
            None => {
                i.kind != ownhealth_imaging::import::REVIEW_KIND
                    && i.kind != SOURCE_GAP
                    && household_item_shows(&mut *conn, i, Some(perm)).await?
            }
            Some(_) => shown_on(&mut *conn, i, perm, &mut decided).await?,
        };
        if let (true, Some(doc)) = (show, i.document_id) {
            *shown.entry(doc).or_insert(0) += 1;
        }
    }
    Ok(shown)
}

/// How many rows a [`Scan`] reads at a time.
pub const SCAN_BATCH: i64 = 200;

/// The review queue read a batch of [`SCAN_BATCH`] rows at a time, in the list's order (`created_at`,
/// `id`), so a list page or a count holds one batch of rows (and their payloads) in memory at most.
/// Each batch seeks past the last row of the one before, so a row closed between two batches moves no
/// open row out of reach, as a raw offset would.
pub struct Scan<'k> {
    query: ItemQuery,
    kinds: &'k [(&'k str, &'k [Uuid])],
    done: bool,
}

impl<'k> Scan<'k> {
    /// A scan of `query` (its `limit`, `offset` and `after` are the scan's own) with
    /// [`review::list_items_with_kind_profiles`]'s narrower profiles per kind.
    pub fn new(query: ItemQuery, kinds: &'k [(&'k str, &'k [Uuid])]) -> Self {
        Scan {
            query: ItemQuery {
                limit: SCAN_BATCH,
                offset: 0,
                after: None,
                ..query
            },
            kinds,
            done: false,
        }
    }

    /// The next batch; empty once the queue has no more rows. A ClinVar alert that this reader does not have is not in
    /// it: the query leaves out the ones of the other reader, and [`leave_out_hidden_alerts`] the ones whose change does
    /// not show to a minor's guardians now and the ones whose reader changed since the first batch.
    pub async fn next(&mut self, conn: &mut PgConnection) -> Result<Vec<ReviewItem>> {
        if self.query.minors.is_none() {
            let persons = self.query.profile_ids.as_deref().unwrap_or_default();
            self.query.minors = Some(minors_among(&mut *conn, persons).await?);
        }
        let minors = self.query.minors.clone().unwrap_or_default();
        while !self.done {
            let mut batch = review::list_items_with_kind_profiles(&mut *conn, &self.query, self.kinds).await?;
            self.done = (batch.len() as i64) < SCAN_BATCH;
            self.query.after = batch.last().map(|i| (i.created_at, i.id));
            leave_out_hidden_alerts(&mut *conn, &mut batch, &minors).await?;
            if !batch.is_empty() {
                return Ok(batch);
            }
        }
        Ok(Vec::new())
    }
}

/// The items of the household itself show only to who can review on some profile: a permission of the
/// caller that does, for [`household_item_shows`].
pub fn household_reviewer<'a>(perms: impl IntoIterator<Item = &'a Permission>) -> Option<&'a Permission> {
    perms.into_iter().find(|p| p.can("review"))
}

/// Whether item `i`, which names no profile, shows to the caller `reviewer` is a permission of
/// ([`household_reviewer`]). A shared-relative item never shows without a profile: its check needs the
/// reader's grant there ([`ownhealth_core::family::intake::item_opens`]).
///
/// An item that says two documents are alike is filed without a profile when neither had one. It keeps
/// naming the earlier one after that is assigned to a profile, so from then on it shows only to who may
/// open that document there (issue 615). The caller's own grant decides on every profile, so the answer
/// does not depend on which profile `reviewer` is for.
pub async fn household_item_shows(
    conn: &mut PgConnection,
    i: &ReviewItem,
    reviewer: Option<&Permission>,
) -> Result<bool> {
    let Some(reviewer) = reviewer else {
        return Ok(false);
    };
    if ownhealth_core::family::intake::is_family_kind(&i.kind) {
        return Ok(false);
    }
    if i.kind != NEAR_DUPLICATE {
        return Ok(true);
    }
    let (Some(document), Some(earlier)) = (i.document_id, i.ref_id) else {
        return Ok(false);
    };
    let own = reviewer.own_only();
    for id in [document, earlier] {
        let on: Option<Option<Uuid>> = sqlx::query_scalar("select profile_id from document where id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
        let shows = match on {
            // on no profile: the household's, as the item
            Some(None) => true,
            Some(Some(_)) => ownhealth_core::documents::file_opens_anywhere(&mut *conn, &own, id).await?,
            None => false,
        };
        if !shows {
            return Ok(false);
        }
    }
    Ok(true)
}

/// How many open items the list shows the caller, ordinary and emergency alike: the list's `open` and
/// `review_open` on `/api/me`. `perms` are the caller's permissions on the profiles to count.
pub async fn count_shown(conn: &mut PgConnection, household: Uuid, perms: &[&Permission]) -> Result<i64> {
    Ok(count_shown_by_kind(conn, household, perms).await?.values().sum())
}

/// [`count_shown`] per review kind: the list's `open_by_kind`, so a screen that counts one kind (the
/// Import & review cards) counts the whole queue, not the first page of it. A kind with no item shown
/// has no key. It reads the queue a [`Scan`] batch at a time, so a large backlog never sits in memory
/// whole.
pub async fn count_shown_by_kind(
    conn: &mut PgConnection,
    household: Uuid,
    perms: &[&Permission],
) -> Result<BTreeMap<String, i64>> {
    let reviewer = household_reviewer(perms.iter().copied());
    let by_profile: HashMap<Uuid, &Permission> = perms.iter().map(|p| (p.profile.id, *p)).collect();
    // the list's own query: a held study or a sync alert counts only where the list shows it
    let imaging_profiles = imaging_review_profiles(perms.iter().copied());
    let gap_profiles = gap_review_profiles(perms.iter().copied());
    let kinds = [
        (ownhealth_imaging::import::REVIEW_KIND, imaging_profiles.as_slice()),
        (SOURCE_GAP, gap_profiles.as_slice()),
    ];
    let mut scan = Scan::new(
        ItemQuery {
            household_id: Some(household),
            profile_ids: Some(by_profile.keys().copied().collect()),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
        &kinds,
    );
    let mut decided = Opens::default();
    let mut shown = BTreeMap::new();
    loop {
        let batch = scan.next(&mut *conn).await?;
        if batch.is_empty() {
            break;
        }
        decided.batch = ReviewBatch::read(&mut *conn, &batch).await?;
        for i in batch {
            let show = match i.profile_id.map(|pid| by_profile.get(&pid)) {
                None => household_item_shows(&mut *conn, &i, reviewer).await?,
                Some(Some(p)) => shown_on(&mut *conn, &i, p, &mut decided).await?,
                Some(None) => false,
            };
            if show {
                *shown.entry(i.kind).or_insert(0) += 1;
            }
        }
    }
    Ok(shown)
}

/// The document and page of every open row read from a document (`candidate_row`) on the profile of
/// `perm` that the review list would show the caller, each pair once: what MCP list_pending_documents
/// counts as waiting (issue 556). A row that names no page keeps its document with no page. It asks for
/// no review right, as an agent that may only propose lists the documents too.
pub async fn shown_held_rows(conn: &mut PgConnection, perm: &Permission) -> Result<BTreeSet<(Uuid, Option<i32>)>> {
    let mut scan = Scan::new(
        ItemQuery {
            household_id: Some(perm.profile.household_id),
            profile_ids: Some(vec![perm.profile.id]),
            status: Some("open".into()),
            kind: Some("candidate_row".into()),
            ..ItemQuery::default()
        },
        &[],
    );
    let mut decided = Opens::default();
    let mut shown = BTreeSet::new();
    loop {
        let batch = scan.next(&mut *conn).await?;
        if batch.is_empty() {
            break;
        }
        decided.batch = ReviewBatch::read(&mut *conn, &batch).await?;
        for i in &batch {
            let Some(doc) = i.document_id.filter(|_| i.profile_id == Some(perm.profile.id)) else {
                continue;
            };
            if shown_on(&mut *conn, i, perm, &mut decided).await? {
                shown.insert((doc, held_page(&i.payload)));
            }
        }
    }
    Ok(shown)
}

/// The page a held row was read from: its own `page_no`, else its source's.
fn held_page(payload: &Value) -> Option<i32> {
    let page = [payload.get("page_no"), payload.pointer("/src/page_no")]
        .into_iter()
        .flatten()
        .find(|page| !page.is_null())?;
    match page {
        Value::String(page) => page.parse().ok(),
        page => page.as_i64().and_then(|page| i32::try_from(page).ok()),
    }
    .filter(|page| *page >= 0)
}

/// The profiles whose held imaging studies the caller sees: review and read:records ([`visible`]).
pub fn imaging_review_profiles<'a>(perms: impl IntoIterator<Item = &'a Permission>) -> Vec<Uuid> {
    perms
        .into_iter()
        .filter(|p| p.can("review") && p.has("read:records"))
        .map(|p| p.profile.id)
        .collect()
}

/// The profiles whose sync alerts the caller sees: the ones it manages ([`visible`]).
pub fn gap_review_profiles<'a>(perms: impl IntoIterator<Item = &'a Permission>) -> Vec<Uuid> {
    perms
        .into_iter()
        .filter(|p| p.can("review") && can_manage(p))
        .map(|p| p.profile.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::held_page;

    #[test]
    fn a_held_row_names_its_page_or_none() {
        for (payload, page) in [
            (json!({"page_no": 2, "src": {"page_no": 5}}), Some(2)),
            (json!({"page_no": null, "src": {"page_no": 5}}), Some(5)),
            (json!({"src": {"page_no": "3"}}), Some(3)),
            (json!({"page_no": 0}), Some(0)),
            (json!({"page_no": -1}), None),
            (json!({"page_no": "two"}), None),
            (json!({"page_no": 99_999_999_999_i64}), None),
            (json!({"src": {}}), None),
            (json!({}), None),
        ] {
            assert_eq!(held_page(&payload), page, "{payload}");
        }
    }
}
