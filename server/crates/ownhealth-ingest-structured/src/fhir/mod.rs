//! FHIR R4 Bundle / IPS / NDJSON import (`ingest/fhir/__init__.py`; ingestion.md 3.3, architecture.md
//! 9). Job kind `import.fhir_bundle`.
//!
//! Accepts a Bundle (`collection`, `document` with a Composition as in IPS, `searchset`,
//! `transaction`), NDJSON (one resource or Bundle per line) or a single resource. Each resource keeps
//! its received JSON in `fhir` and gets `src(kind='fhir_import', import_ref='<Bundle.id>/<type>/<id>')`.
//!
//! - Observations go through `review::route_fact`: a valid LOINC code (format and check digit) and a
//!   UCUM unit, with the Patient matching the profile, auto-accept; anything else waits in review.
//! - Condition, AllergyIntolerance, Immunization, Procedure, Encounter (a visit), MedicationStatement
//!   and MedicationRequest become records under the same auto-accept rule; held ones wait in review as `fhir_unmapped` with
//!   the projected record in the payload, and accepting creates it.
//! - Other resource types are stored as received (the bundle is the blob) and listed in review as
//!   `fhir_unmapped`, "stored, not projected". Nothing is dropped.
//! - A resource already imported with the same JSON is skipped; one that changed upstream goes to
//!   review with reason `conflict`, and accepting it supersedes the old version. "The same resource"
//!   means the same type/id from the same issuer (`issuer_key`).
//! - A connector pull ([`import_pull`]) first asks the source's `source_item` ledger, keyed
//!   `<type>/<id>@<versionId or sha>` (and the Medication's sha for a medicine named only by
//!   reference), and skips what the source sent before; its unmapped resources become one
//!   `fhir_unmapped_summary` item per type (connectors.md 6.2).

pub mod mapping;
pub(crate) mod smart_medication;
pub mod synthetic;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, FixedOffset, Utc};
use futures::future::BoxFuture;
use ownhealth_core::acceptance::{Check, DEFAULT_THRESHOLD, auto_accept};
use ownhealth_core::access::{Profile, get_profile};
use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::family::{self, MemberIn};
use ownhealth_core::fhir::versions::{
    ImportSource, ResourceIdentity, Version, lock_versions, resource_versions, reviewed_version,
};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::observations::{EffectiveTiming, ObservationIn};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record, supersede_record};
use ownhealth_core::review::{ReviewItem, ReviewItemIn, RouteFact, create_item, route_fact};
use ownhealth_core::{Error, Result};
use ownhealth_normalize as normalize;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::py::{self, truthy};
use mapping::Mapped;

/// Normalizer reasons about resolving the printed name; a valid received LOINC code makes them moot.
const NAME_RESOLUTION: [&str; 2] = ["unmapped", "loinc_unknown"];

/// Whether `obs` is a tobacco smoking status (LOINC 72166-2) whose stored answer is one of the SNOMED
/// CT codes in [`normalize::SMOKING`], sent as a SNOMED CT coding of the value of the part of `resource`
/// the row came from (`suffix`): the resource itself or one of its components.
fn coded_smoking_status(obs: &ObservationIn, resource: &Value, suffix: &str) -> bool {
    let Some(code) = obs.value_code.as_deref() else {
        return false;
    };
    let source = match suffix.strip_prefix("#component") {
        None if suffix.is_empty() => resource,
        Some(i) => match i.parse::<usize>().ok().and_then(|i| resource["component"].get(i)) {
            Some(component) => component,
            None => return false,
        },
        None => return false,
    };
    obs.loinc.as_deref() == Some(normalize::SMOKING_LOINC)
        && normalize::SMOKING.iter().any(|(known, _)| *known == code)
        && source["valueCodeableConcept"]["coding"]
            .as_array()
            .is_some_and(|codings| {
                codings
                    .iter()
                    .any(|c| c["system"] == mapping::SNOMED && c["code"] == code)
            })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Where the resource sits in the file: `/entry/3/resource`, `L12`, `/`.
    pub pointer: String,
    pub resource: Value,
    pub full_url: Option<String>,
}

impl Entry {
    fn rtype(&self) -> &str {
        self.resource
            .get("resourceType")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
}

/// What a FHIR file holds: the Bundle.id of a JSON Bundle, its entries, and how many of its Bundles
/// carry a sensitive `meta.security` label. A labelled Bundle counts whether or not it holds an entry,
/// since the stored file keeps the label ([`import_read`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Read {
    pub bundle_id: Option<String>,
    pub entries: Vec<Entry>,
    pub labelled_bundles: i64,
}

/// (Bundle.id, entries) of a JSON file or an NDJSON file: [`read`] without the Bundle labels.
pub fn read_entries(data: &[u8], ndjson: bool) -> Result<(Option<String>, Vec<Entry>)> {
    read(data, ndjson).map(|r| (r.bundle_id, r.entries))
}

/// A JSON file or an NDJSON file, read as FHIR.
pub fn read(data: &[u8], ndjson: bool) -> Result<Read> {
    let mut out = Read::default();
    ownhealth_core::fhir::file::read(data, ndjson, |line, resource| {
        if line.is_none() && resource["resourceType"] == "Bundle" {
            out.bundle_id = py::get_truthy(Some(&resource), "id").map(|id| py::py_str(Some(id)));
        }
        let prefix = line.map_or_else(String::new, |number| format!("L{number}"));
        expand(resource, &prefix, &mut out);
    })?;
    Ok(out)
}

fn expand(res: Value, prefix: &str, out: &mut Read) {
    let at = if prefix.is_empty() { "/" } else { prefix };
    if res["resourceType"] != "Bundle" {
        out.entries.push(Entry {
            pointer: at.to_string(),
            resource: res,
            full_url: None,
        });
        return;
    }
    // A sensitive label on the Bundle covers every entry in it, so its facts, its held review item
    // and the document's `sensitive` flag read it as the entry's own. Each scope is resolved on its
    // own first: the Bundle's tags and labels give its sensitivity, an entry's give the entry's, and
    // the entry takes both as our exact tags. An inherited `reproductive` thus never hides the
    // entry's own HL7 SEX label. The Bundle's HL7 labels travel too, for readers that know only
    // those. A code under our tag system that we do not know fails closed: the Bundle counts as
    // labelled, and the first such code travels to each entry, which is then held for a person.
    // An entry takes at most one tag per known sensitivity plus that one code. The Bundle counts on
    // its own too, so a labelled Bundle with no entry still makes its file sensitive.
    let bundle = mapping::sensitivity(&res);
    let unknown = ownhealth_core::fhir::local::exported_sensitivity(&res)
        .1
        .into_iter()
        .next();
    let labelled = !bundle.is_empty() || unknown.is_some();
    let labels = if labelled {
        out.labelled_bundles += 1;
        mapping::sensitive_labels(py::list(res.get("meta"), "security"))
    } else {
        Vec::new()
    };
    if let Some(Value::Array(entries)) = res.get("entry") {
        for (i, e) in entries.iter().enumerate() {
            if let Some(r) = e.get("resource").filter(|r| r.is_object()) {
                let mut resource = r.clone();
                if labelled {
                    let mut tags: BTreeSet<String> = mapping::sensitivity(&resource).into_iter().collect();
                    tags.extend(bundle.iter().cloned());
                    let exact: Vec<Value> = tags
                        .iter()
                        .chain(unknown.as_ref())
                        .map(|code| json!({"system": family::SENSITIVITY_TAG, "code": code}))
                        .collect();
                    inherit_labels(&mut resource, "security", &labels);
                    inherit_labels(&mut resource, "tag", &exact);
                }
                out.entries.push(Entry {
                    pointer: format!("{prefix}/entry/{i}/resource"),
                    resource,
                    full_url: e.get("fullUrl").and_then(Value::as_str).map(String::from),
                });
            }
        }
    }
}

/// Add `labels` (a Bundle's sensitivity labels or tags, one per code) to an entry resource's own
/// `meta.<key>` (`security` or `tag`), once each.
fn inherit_labels(resource: &mut Value, key: &str, labels: &[Value]) {
    if labels.is_empty() {
        return;
    }
    let meta = &mut resource["meta"];
    if !meta.is_object() {
        *meta = json!({});
    }
    let own = &mut meta[key];
    if !own.is_array() {
        *own = json!([]);
    }
    if let Some(own) = own.as_array_mut() {
        for label in labels {
            if !own.contains(label) {
                own.push(label.clone());
            }
        }
    }
}

/// A summary stored in `document.flags.import` (or `job.result`).
pub(crate) fn summary_from(v: &Value) -> ImportSummary {
    let n = |k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
    ImportSummary {
        document_id: v.get("document_id").map(|d| py::py_str(Some(d))).unwrap_or_default(),
        accepted: n("accepted"),
        queued: n("queued"),
        skipped: n("skipped"),
        reasons: v
            .get("reasons")
            .and_then(Value::as_object)
            .map(|m| m.iter().map(|(k, c)| (k.clone(), c.as_i64().unwrap_or(0))).collect())
            .unwrap_or_default(),
    }
}

/// A FHIR/IPS bundle (json or ndjson) already stored as a blob.
pub async fn import_fhir(conn: &mut PgConnection, blobs: &BlobStore, document_id: Uuid) -> Result<ImportSummary> {
    import_fhir_for_profile(conn, blobs, document_id, None).await
}

pub(crate) async fn import_fhir_for_profile(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    reviewed: Option<(Uuid, bool)>,
) -> Result<ImportSummary> {
    let approved_profile = reviewed.map(|(profile, _)| profile);
    let Some(doc) = crate::jobs::lock_profile_then_document(&mut *conn, document_id, approved_profile).await? else {
        let mut summary = ImportSummary::new(document_id.to_string());
        summary.reasons.insert("not_assigned_or_retracted".into(), 1);
        return Ok(summary);
    };
    let (profile_id, sha, mime, filename, flags, active) = (
        doc.profile_id,
        doc.sha,
        doc.mime,
        doc.filename,
        doc.flags,
        doc.status == "active",
    );
    if !active || approved_profile.is_some() && profile_id != approved_profile {
        let mut summary = ImportSummary::new(document_id.to_string());
        summary.reasons.insert("not_assigned_or_retracted".into(), 1);
        return Ok(summary);
    }
    if let Some(done) = flags.get("import").filter(|d| truthy(Some(d))) {
        return Ok(summary_from(done)); // the job ran before (a retry, or the same bytes uploaded again)
    }
    if approved_profile.is_some() {
        ownhealth_core::documents::mark_reviewed_ingest(&mut *conn, document_id).await?;
    }
    let profile_id =
        profile_id.ok_or_else(|| Error::Invalid("assign the document to a profile before importing it".into()))?;
    let profile = get_profile(&mut *conn, profile_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("unknown profile {profile_id}")))?;
    let ndjson = reviewed.map_or_else(
        || mime == "application/fhir+ndjson" || filename.unwrap_or_default().to_lowercase().ends_with(".ndjson"),
        |(_, ndjson)| ndjson,
    );
    let file = read(&blobs.get_bytes(BlobOwner::Profile(profile_id), &sha)?, ndjson)?;
    let key = file.bundle_id.clone().unwrap_or_else(|| format!("doc-{}", &sha[..12]));
    let (summary, identity) = import_read(conn, &file, &profile, document_id, &key, "FHIR").await?;
    mark_imported(conn, document_id, &summary, Some(&identity)).await?;
    Ok(summary)
}

pub async fn mark_imported(
    conn: &mut PgConnection,
    document_id: Uuid,
    summary: &ImportSummary,
    identity: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "update document set flags = flags || jsonb_build_object('import', cast($1 as jsonb)), \
         identity_match = coalesce($2, identity_match) where id = $3",
    )
    .bind(summary.to_value())
    .bind(identity)
    .bind(document_id)
    .execute(conn)
    .await?;
    Ok(())
}

// ---------------------------------------------------------- connector pulls ----

/// What one connector pull brought (connectors.md 6.2, "One bundle per pull"). Every entry of the
/// bundle is counted once: `seen = new + duplicate + context`, so nothing leaves without a number.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PullSummary {
    pub summary: ImportSummary,
    /// Entries in the bundle.
    pub seen: i64,
    /// Resources imported this time: sent for the first time, or in a new version.
    pub new: i64,
    /// Resources not imported again: this source sent them before, in a pull that still holds them,
    /// or a fact or an open review item of another import already holds them.
    pub duplicate: i64,
    /// Context for the others (Patient, Practitioner, DiagnosticReport, ...): read, kept in the bundle.
    pub context: i64,
    /// Entries per resource type, context included.
    pub counted: BTreeMap<String, i64>,
}

/// A summary item lists this many import refs; the stored bundle holds every resource.
const SUMMARY_REFS: usize = 20;

/// The note of a resource whose type has no table.
const UNMAPPED_TYPE: &str = "stored, not projected";

/// Context for the others: read for references and identity, kept in the stored bundle, not imported.
fn is_context(rtype: &str) -> bool {
    mapping::SUPPORTING.contains(&rtype) || rtype == "DiagnosticReport"
}

/// `sha-<16 hex>` of a resource's JSON, keys sorted.
fn json_sha(r: &Value) -> String {
    format!(
        "sha-{}",
        &hex::encode(Sha256::digest(py::dumps_sorted(r).as_bytes()))[..16]
    )
}

/// The id a resource is known by in this importer: its own, or a hash of its JSON when it has none.
fn resource_id(r: &Value) -> String {
    py::get_truthy(Some(r), "id").map_or_else(|| json_sha(r), |id| py::py_str(Some(id)))
}

/// What a server writes into `meta` about its own copy, not about the resource: when it last stored
/// it, its version counter and the system it came from. Blue Button sends `lastUpdated` and no
/// `versionId`, and restamps it when it reloads its data. `meta.tag` and `meta.security` stay in:
/// they label the resource itself (adjudicated, restricted).
const SERVER_META: [&str; 3] = ["lastUpdated", "versionId", "source"];

/// [`json_sha`] of a resource without [`SERVER_META`], so a server that only restamps a resource
/// sends the same item again.
pub(crate) fn content_sha(r: &Value) -> String {
    let mut r = r.clone();
    let emptied = match r.get_mut("meta") {
        Some(Value::Object(meta)) => {
            for k in SERVER_META {
                meta.shift_remove(k);
            }
            meta.is_empty()
        }
        _ => false,
    };
    if emptied && let Some(o) = r.as_object_mut() {
        o.shift_remove("meta");
    }
    json_sha(&r)
}

/// The `source_item` key of a pulled resource: `<type>/<id>@<versionId>`, or `@sha-<16 hex>` of its
/// content ([`content_sha`]: the JSON without `meta.lastUpdated`, `meta.versionId` and `meta.source`)
/// when the server sends no version. A changed resource is a new item either way; a restamped one is
/// not.
pub fn pull_key(r: &Value) -> String {
    let version = r
        .get("meta")
        .and_then(|m| m.get("versionId"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map_or_else(|| content_sha(r), String::from);
    let id = py::get_truthy(Some(r), "id").map_or_else(|| content_sha(r), |id| py::py_str(Some(id)));
    format!("{}/{id}@{version}", py::py_str(r.get("resourceType")))
}

/// The connector run a [`Run`] imports for: its source, its bundle and the unmapped resources it
/// groups.
struct Pull<'a> {
    source_id: Uuid,
    kind: &'a str,
    label: &'a str,
    sha: &'a str,
    fhir_base: Option<&'a str>,
    /// resource type -> the resources of that type with no table, in this run
    unmapped: BTreeMap<String, Unmapped>,
}

/// What a run did with each entry, counted once each; how many of its resources OwnHealth does not
/// project (no table, not readable, or skipped by the mapper); and how many are sensitive, whatever
/// the run did with them. Both counts include duplicates.
#[derive(Debug, Clone, Copy, Default)]
struct Tally {
    new: i64,
    duplicate: i64,
    context: i64,
    unprojected: i64,
    sensitive: i64,
}

#[derive(Default)]
struct Unmapped {
    count: i64,
    notes: BTreeMap<String, i64>,
    refs: Vec<String>,
    /// their ledger keys, written once the summary item is
    keys: BTreeSet<String>,
}

/// What [`Run::import_one`] did with a resource, for the ledger.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Held {
    /// This import holds it now: a fact, a review item, or the mapper's skip.
    Here,
    /// Waits for the summary item of its type ([`Run::queue_grouped`]).
    Grouped,
    /// Not imported: a fact or an open review item of another import holds it. The ledger stays
    /// silent, so a later pull imports it once that one is gone (retracted, dismissed).
    Elsewhere,
}

/// A bundle a connector pulled for the profile of its source, already stored as that profile's
/// document (bytes first). The import is the file one, with these differences:
///
/// - Each resource is looked up in `source_item` as [`pull_key`] first. One this source sent before,
///   in a pull that still holds it, is skipped as a duplicate, so the next pull never brings back what
///   a person dismissed, and a new version is imported once. The ledger names this pull only for what
///   it holds: a resource that a fact or an open item of another import holds is left out, and comes
///   in on a later pull once that one is gone. An Observation is keyed row by row, so each component
///   of a panel follows that rule on its own. A medicine named only by `medicationReference` is
///   keyed with the Medication it points at, so a pull that first brings that Medication imports it
///   once.
/// - Resources of a type with no table become one `fhir_unmapped_summary` item per type, with their
///   count, the bundle as its document and a sample of their refs, in place of one item each. Their
///   ledger rows are written after that item. A mapped type that does not project (an Observation
///   without a value) stays one `fhir_unmapped` item with its note, as from a file.
/// - A bundle that holds resources OwnHealth does not project is flagged `unprojected`: nothing read
///   them for sensitivity, so `documents::document_is_sensitive` keeps the file behind read:sensitive.
///   A bundle that holds a sensitive resource is flagged `sensitive` the same way, read from every
///   entry before the ledger or the dedupe can skip it: the mapped value's sensitivity, or a
///   sensitive `meta.security` label on any resource, context included. A daily pull of the same
///   sensitive fact imports nothing new, and its file holds that fact all the same. An uploaded file
///   is read for `sensitive` by the same code ([`Run::one`]).
///
/// The caller owns the transaction (RUST-CONTRACTS.md), and runs one pull per source at a time: the
/// ledger is read, then written, with no lock in between. The `source.poll` job's dedupe key gives
/// that order. A file import ([`import_fhir`]) keeps one item per resource and writes no ledger.
pub async fn import_pull(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    source_id: Uuid,
    document_id: Uuid,
) -> Result<PullSummary> {
    import_pull_with_identity(conn, blobs, source_id, document_id, None).await
}

/// A SMART caller can supply its verified match after locking and checking the profile. The pull runs
/// in a transaction of its own: a savepoint under the caller's, a transaction under a bare connection,
/// so a write that fails leaves nothing of the pull behind.
pub(crate) async fn import_pull_with_identity(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    source_id: Uuid,
    document_id: Uuid,
    identity: Option<&str>,
) -> Result<PullSummary> {
    use sqlx::Connection as _;
    let mut tx = conn.begin().await?;
    match import_pull_in(&mut tx, blobs, source_id, document_id, identity).await {
        Ok(summary) => {
            tx.commit().await?;
            Ok(summary)
        }
        Err(e) => {
            tx.rollback().await?;
            Err(e)
        }
    }
}

async fn import_pull_in(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    source_id: Uuid,
    document_id: Uuid,
    identity: Option<&str>,
) -> Result<PullSummary> {
    let (profile_id, sha, mime, filename, flags): (Option<Uuid>, String, String, Option<String>, Value) =
        sqlx::query_as(
            "select profile_id, encode(blob_sha256, 'hex'), mime, filename, flags from document where id = $1",
        )
        .bind(document_id)
        .fetch_one(&mut *conn)
        .await?;
    let profile_id =
        profile_id.ok_or_else(|| Error::Invalid("a pull is stored on the profile of its connection".into()))?;
    ownhealth_core::access::lock_profile_for_update(&mut *conn, profile_id).await?;
    let (kind, label, source_profile, issuer): (String, String, Option<Uuid>, Option<String>) =
        sqlx::query_as("select kind, label, profile_id, config#>>'{endpoints,issuer}' from source where id = $1")
            .bind(source_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| Error::NotFound(format!("unknown source {source_id}")))?;
    if source_profile != Some(profile_id) {
        return Err(Error::Invalid(
            "a pull is stored on the profile of its connection".into(),
        ));
    }
    let profile = get_profile(&mut *conn, profile_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("unknown profile {profile_id}")))?;
    let ndjson = mime == "application/fhir+ndjson" || filename.unwrap_or_default().to_lowercase().ends_with(".ndjson");
    let file = read(&blobs.get_bytes(BlobOwner::Profile(profile_id), &sha)?, ndjson)?;
    let key = file.bundle_id.clone().unwrap_or_else(|| format!("doc-{}", &sha[..12]));
    let entries = &file.entries;
    let imported_before = flags.get("import").is_some_and(|d| truthy(Some(d)));
    if !imported_before {
        // These bytes were pulled and then retracted (the retraction cleared the import flag), and
        // the same bytes brought the document back: what the ledger says it brought is gone.
        ownhealth_core::dedup::forget_pulled_by(&mut *conn, source_id, document_id).await?;
    }
    let fhir_base = issuer.as_deref().and_then(crate::smart::fhir_base);
    let pull = Pull {
        source_id,
        kind: &kind,
        label: &label,
        sha: &sha,
        fhir_base: fhir_base.as_deref(),
        unmapped: BTreeMap::new(),
    };
    let (summary, identity, tally) = import_with(
        conn,
        entries,
        &profile,
        document_id,
        &key,
        identity,
        &label,
        file.labelled_bundles,
        None,
        Some(pull),
    )
    .await?;
    if tally.unprojected > 0 {
        // `sensitive` is written by `import_with`, for an upload as for a pull
        sqlx::query("update document set flags = flags || jsonb_build_object('unprojected', $1::bigint) where id = $2")
            .bind(tally.unprojected)
            .bind(document_id)
            .execute(&mut *conn)
            .await?;
    }
    if !imported_before {
        mark_imported(conn, document_id, &summary, Some(&identity)).await?;
    }
    let mut counted: BTreeMap<String, i64> = BTreeMap::new();
    for e in entries {
        *counted.entry(e.rtype().to_string()).or_default() += 1;
    }
    Ok(PullSummary {
        summary,
        seen: entries.len() as i64,
        new: tally.new,
        duplicate: tally.duplicate,
        context: tally.context,
        counted,
    })
}

// ----------------------------------------------------------------- importer ----

/// Import resources into one profile. `identity` is computed from the Patient when not given (Apple
/// Health passes the result of its own birth-date check). Returns (summary, identity).
pub async fn import_resources(
    conn: &mut PgConnection,
    entries: &[Entry],
    profile: &Profile,
    document_id: Uuid,
    bundle_key: &str,
    identity: Option<&str>,
    label: &str,
) -> Result<(ImportSummary, String)> {
    let (summary, identity, _) = import_with(
        conn,
        entries,
        profile,
        document_id,
        bundle_key,
        identity,
        label,
        0,
        None,
        None,
    )
    .await?;
    Ok((summary, identity))
}

/// [`import_resources`] for a file [`read`] as FHIR: a Bundle labelled sensitive makes the document
/// sensitive, though it holds no entry.
pub async fn import_read(
    conn: &mut PgConnection,
    file: &Read,
    profile: &Profile,
    document_id: Uuid,
    bundle_key: &str,
    label: &str,
) -> Result<(ImportSummary, String)> {
    import_read_with_signer(conn, file, profile, document_id, bundle_key, label, None).await
}

pub(crate) async fn import_read_with_signer(
    conn: &mut PgConnection,
    file: &Read,
    profile: &Profile,
    document_id: Uuid,
    bundle_key: &str,
    label: &str,
    signer: Option<&str>,
) -> Result<(ImportSummary, String)> {
    let (summary, identity, _) = import_with(
        conn,
        &file.entries,
        profile,
        document_id,
        bundle_key,
        None,
        label,
        file.labelled_bundles,
        signer,
        None,
    )
    .await?;
    Ok((summary, identity))
}

/// [`import_resources`], for a file (`pull` None) or for a connector pull. `labelled_bundles` counts
/// the file's Bundles labelled sensitive ([`Read`]), entries or none.
#[allow(clippy::too_many_arguments)]
async fn import_with(
    conn: &mut PgConnection,
    entries: &[Entry],
    profile: &Profile,
    document_id: Uuid,
    bundle_key: &str,
    identity: Option<&str>,
    label: &str,
    labelled_bundles: i64,
    signer: Option<&str>,
    pull: Option<Pull<'_>>,
) -> Result<(ImportSummary, String, Tally)> {
    if let Some(e) = entries
        .iter()
        .find(|e| !e.resource.is_object() || !e.resource["resourceType"].is_string())
    {
        return Err(Error::Invalid(format!("'resourceType' missing at {}", e.pointer)));
    }
    let mut index: HashMap<String, &Value> = HashMap::new();
    for e in entries {
        let r = &e.resource;
        if let Some(id) = py::get_truthy(Some(r), "id") {
            index.insert(format!("{}/{}", e.rtype(), py::py_str(Some(id))), r);
        }
        if let Some(url) = e.full_url.as_deref().filter(|u| !u.is_empty()) {
            index.insert(url.to_string(), r);
        }
    }
    let run_index = Index(index);
    let smart_medications = pull.as_ref().filter(|p| p.kind == crate::smart::KIND).map(|p| {
        let mut index = smart_medication::Index::default();
        if let Some(base) = p.fhir_base {
            for e in entries.iter().filter(|e| e.rtype() == "Medication") {
                index.insert(base, e.full_url.as_deref(), &e.resource);
            }
        }
        index
    });

    let identity = match identity {
        Some(i) => i.to_string(),
        None => {
            let mut patient = None;
            if let Some(c) = entries.iter().find(|e| e.rtype() == "Composition") {
                patient = run_index.resolve(
                    c.resource
                        .get("subject")
                        .and_then(|s| s.get("reference"))
                        .and_then(Value::as_str),
                );
            }
            let patient = patient.or_else(|| entries.iter().find(|e| e.rtype() == "Patient").map(|e| &e.resource));
            mapping::match_patient(patient, &profile.display_name, profile.birth_date).to_string()
        }
    };

    let mut report_keys: HashMap<String, String> = HashMap::new();
    for e in entries.iter().filter(|e| e.rtype() == "DiagnosticReport") {
        for res in py::list(Some(&e.resource), "result") {
            let target = run_index.resolve(res.get("reference").and_then(Value::as_str));
            if let Some(id) = target.and_then(|t| py::get_truthy(Some(t), "id")) {
                report_keys.insert(
                    format!("Observation/{}", py::py_str(Some(id))),
                    format!("{bundle_key}/DiagnosticReport/{}", py::py_str(e.resource.get("id"))),
                );
            }
        }
    }

    ownhealth_core::access::lock_profile_for_update(&mut *conn, profile.id).await?;
    lock_versions(&mut *conn, profile.id).await?;
    let source = ImportSource::register(conn, document_id, bundle_key, issuer_key(entries), signer).await?;
    let mut run = Run {
        profile,
        document_id,
        bundle_key,
        identity: &identity,
        label,
        index: &run_index,
        smart_medications,
        report_keys,
        source,
        summary: ImportSummary::new(document_id.to_string()),
        reviewed_ingest: ownhealth_core::documents::reviewed_ingest(&mut *conn, document_id).await?,
        pull,
        tally: Tally::default(),
    };
    for e in entries {
        run.one(conn, e).await?;
    }
    run.queue_grouped(conn).await?;
    run.tally.sensitive += labelled_bundles;
    let (summary, tally) = (run.summary, run.tally);
    if tally.sensitive > 0 {
        // the file holds a sensitive resource: `documents::document_is_sensitive` keeps it closed
        sqlx::query("update document set flags = flags || jsonb_build_object('sensitive', $1::bigint) where id = $2")
            .bind(tally.sensitive)
            .bind(document_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok((summary, identity, tally))
}

struct Index<'a>(HashMap<String, &'a Value>);

impl<'a> Index<'a> {
    fn resolve(&self, reference: Option<&str>) -> Option<&'a Value> {
        let r = reference.filter(|r| !r.is_empty())?;
        if let Some(v) = self.0.get(r) {
            return Some(v);
        }
        let parts: Vec<&str> = r.trim_end_matches('/').split('/').collect();
        let tail = parts[parts.len().saturating_sub(2)..].join("/");
        self.0.get(&tail).copied()
    }
}

/// Who issued these resource ids, as a short hash, or None when the file does not say.
pub fn issuer_key(entries: &[Entry]) -> Option<String> {
    let patient = entries
        .iter()
        .find(|e| e.resource.get("resourceType").and_then(Value::as_str) == Some("Patient"))
        .map(|e| &e.resource);
    let mut key = None;
    for ident in py::list(patient, "identifier") {
        if ident.is_object()
            && let Some(value) = py::get_truthy(Some(ident), "value")
        {
            let system = py::get_truthy(Some(ident), "system")
                .map(|s| py::py_str(Some(s)))
                .unwrap_or_default();
            key = Some(format!("identifier:{system}|{}", py::py_str(Some(value))));
            break;
        }
    }
    if key.is_none() {
        for e in entries {
            let url = e.full_url.as_deref().unwrap_or_default();
            let tail = format!(
                "/{}/{}",
                py::py_str(e.resource.get("resourceType")),
                py::py_str(e.resource.get("id"))
            );
            if (url.starts_with("http://") || url.starts_with("https://")) && url.ends_with(&tail) {
                key = Some(format!("base:{}", url[..url.len() - tail.len()].trim_end_matches('/')));
                break;
            }
        }
    }
    if key.is_none()
        && let Some(id) = py::get_truthy(patient, "id")
    {
        key = Some(format!("patient:{}", py::py_str(Some(id))));
    }
    key.map(|k| hex::encode(Sha256::digest(k.as_bytes()))[..16].to_string())
}

struct Run<'a> {
    profile: &'a Profile,
    document_id: Uuid,
    bundle_key: &'a str,
    identity: &'a str,
    label: &'a str,
    index: &'a Index<'a>,
    smart_medications: Option<smart_medication::Index<'a>>,
    report_keys: HashMap<String, String>,
    source: ImportSource,
    summary: ImportSummary,
    reviewed_ingest: bool,
    /// Set for a connector pull: the `source_item` ledger and grouped unmapped resources.
    pull: Option<Pull<'a>>,
    tally: Tally,
}

impl Run<'_> {
    fn count(&mut self, reasons: &[String]) {
        for r in reasons {
            *self.summary.reasons.entry(r.clone()).or_default() += 1;
        }
    }

    fn skipped(&mut self, reason: &str) {
        self.summary.skipped += 1;
        self.count(&[reason.to_string()]);
    }

    fn src(&self, reference: &str, when: Option<DateTime<FixedOffset>>) -> SrcIn {
        let day = when.map_or_else(
            || "no date".to_string(),
            |w| w.date_naive().format("%Y-%m-%d").to_string(),
        );
        let after = reference.split_once('/').map_or(reference, |(_, rest)| rest);
        let rtype = after.split('/').next().unwrap_or_default();
        SrcIn {
            profile_id: Some(self.profile.id),
            document_id: Some(self.document_id),
            import_ref: Some(reference.to_string()),
            fhir_bundle_key: Some(self.bundle_key.to_string()),
            label: Some(format!("{} · {rtype} · {day}", self.label)),
            ..SrcIn::new("fhir_import")
        }
    }

    /// (skip, superseded candidate). Same JSON from the same issuer: skip. Changed at the same issuer: a
    /// conflict check naming the version it would replace, even when another issuer already holds the
    /// new JSON. Same JSON only from another issuer: skip. Another issuer's id otherwise: a separate fact.
    /// `medicine` is the (name, code) a medication read from the Medication it references: the stored
    /// JSON is the request alone, so a changed Medication behind an unchanged request is a change too.
    async fn dedupe(
        &self,
        conn: &mut PgConnection,
        identity: &ResourceIdentity<'_>,
        checks: &mut Vec<Check>,
    ) -> Result<(bool, Option<Uuid>)> {
        if self
            .source
            .pending(
                conn,
                self.profile.id,
                identity.tail,
                identity.resource,
                self.reviewed_ingest,
            )
            .await?
        {
            return Ok((true, None));
        }
        // An assistant-supplied bundle cannot use a candidate's payload to discover a
        // previous protected resource or its identifier.
        if self.reviewed_ingest {
            return Ok((false, None));
        }
        let existing = resource_versions(conn, self.profile.id, &self.source, identity, false).await?;
        // the issuer's own versions decide first: another issuer's copy never hides its update
        if existing.iter().any(|version| version.same_issuer && version.same_json) {
            return Ok((true, None));
        }
        if let Some(version) = existing.iter().find(|version| version.same_issuer) {
            checks.push(Check {
                detail: Some("changed since import".into()),
                ..Check::fail("upstream_version", "conflict")
            });
            return Ok((false, Some(version.id)));
        }
        if existing.iter().any(|version| version.same_json) {
            return Ok((true, None));
        }
        Ok((false, None))
    }

    /// A pull's resource of a type with no table: counted into its type's summary item
    /// ([`Self::queue_grouped`]), its ledger key with it.
    fn group_unmapped(&mut self, e: &Entry, reference: &str, key: &str) {
        let Some(pull) = self.pull.as_mut() else {
            return;
        };
        let group = pull.unmapped.entry(e.rtype().to_string()).or_default();
        group.count += 1;
        *group.notes.entry(UNMAPPED_TYPE.to_string()).or_default() += 1;
        if group.refs.len() < SUMMARY_REFS {
            group.refs.push(reference.to_string());
        }
        group.keys.insert(key.to_string());
        self.count(&["unmapped".to_string()]);
    }

    async fn queue_unmapped(&mut self, conn: &mut PgConnection, e: &Entry, note: &str, reference: &str) -> Result<()> {
        let payload = json!({
            "projection": null,
            "note": note,
            "resource_type": e.rtype(),
            "json_pointer": e.pointer,
            "src": {"import_ref": reference, "fhir_bundle_key": self.bundle_key},
            "resource": e.resource,
        });
        create_item(
            conn,
            &ReviewItemIn {
                kind: "fhir_unmapped".into(),
                household_id: Some(self.profile.household_id),
                profile_id: Some(self.profile.id),
                document_id: Some(self.document_id),
                reasons: vec!["unmapped".into()],
                payload,
                ..ReviewItemIn::default()
            },
        )
        .await?;
        self.summary.queued += 1;
        self.count(&["unmapped".to_string()]);
        Ok(())
    }

    /// A pull's resources of types with no table: one `fhir_unmapped_summary` item per type, with
    /// the count, the notes, the source and the first refs. The pulled bundle is the item's document
    /// and holds every resource as received. Review accepts none: a person reads it and dismisses it.
    /// The ledger rows of a type are written after its item, so a failed write leaves them unpulled
    /// even on a connection with no transaction.
    async fn queue_grouped(&mut self, conn: &mut PgConnection) -> Result<()> {
        let Some(pull) = self.pull.as_mut() else {
            return Ok(());
        };
        let groups = std::mem::take(&mut pull.unmapped);
        let (source_id, sha) = (pull.source_id, pull.sha.to_string());
        let source = json!({"id": source_id.to_string(), "kind": pull.kind, "label": pull.label});
        for (rtype, group) in groups {
            let payload = json!({
                "projection": null,
                "resource_type": rtype,
                "count": group.count,
                "notes": group.notes,
                "source": source,
                "import_refs": group.refs,
            });
            create_item(
                &mut *conn,
                &ReviewItemIn {
                    kind: "fhir_unmapped_summary".into(),
                    household_id: Some(self.profile.household_id),
                    profile_id: Some(self.profile.id),
                    document_id: Some(self.document_id),
                    reasons: vec!["unmapped".into()],
                    payload,
                    ..ReviewItemIn::default()
                },
            )
            .await?;
            self.summary.queued += 1;
            for key in &group.keys {
                ownhealth_core::dedup::record_pulled(
                    &mut *conn,
                    source_id,
                    key,
                    &sha,
                    self.document_id,
                    self.profile.id,
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn one(&mut self, conn: &mut PgConnection, e: &Entry) -> Result<()> {
        let r = &e.resource;
        let rtype = e.rtype();
        let pulled = self.pull.as_ref().map(|p| (p.source_id, p.sha.to_string()));
        // the stored file, a pull's bundle or an upload, holds every entry as received, whatever this
        // run does with it below
        // Unknown local labels must also restrict the source file, even without a projected row.
        let labelled =
            !mapping::sensitivity(r).is_empty() || !ownhealth_core::fhir::local::exported_sensitivity(r).1.is_empty();
        if is_context(rtype) && ownhealth_core::health_log::kind_for_fhir(r).is_none() {
            self.tally.context += 1;
            self.tally.sensitive += i64::from(labelled);
            return Ok(()); // context for the others; kept in the stored bundle
        }
        let m = self.map(e);
        if labelled || mapped_sensitive(m.as_ref()) {
            self.tally.sensitive += 1;
        }
        let Some((source_id, sha)) = pulled else {
            self.import_one(&mut *conn, e, m, "").await?;
            return Ok(());
        };
        if matches!(m, None | Some(Mapped::Unmapped(_) | Mapped::Skip(_))) {
            // the bundle holds it as received, and nothing read it for sensitivity
            self.tally.unprojected += 1;
        }
        // A pull asks the source's ledger first: a resource it sent before, in this version, in a
        // pull that still holds it, is not imported again, whatever a person did with it since. One
        // this run already grouped (twice in the bundle) waits for its summary's ledger row.
        let key = self.ledger_key(e);
        let m = match m {
            Some(Mapped::Observations(rows)) => return self.pull_rows(conn, e, rows, &key, source_id, &sha).await,
            other => other,
        };
        let grouped = self
            .pull
            .as_ref()
            .is_some_and(|p| p.unmapped.get(rtype).is_some_and(|g| g.keys.contains(&key)));
        if grouped || ownhealth_core::dedup::pulled_before(&mut *conn, source_id, &key, self.profile.id).await? {
            self.tally.duplicate += 1;
            self.skipped("duplicate");
            return Ok(());
        }
        match self.import_one(&mut *conn, e, m, &key).await? {
            Held::Here => {
                self.tally.new += 1;
                ownhealth_core::dedup::record_pulled(
                    &mut *conn,
                    source_id,
                    &key,
                    &sha,
                    self.document_id,
                    self.profile.id,
                )
                .await?;
            }
            Held::Grouped => self.tally.new += 1,
            Held::Elsewhere => self.tally.duplicate += 1,
        }
        Ok(())
    }

    /// A pull's Observation, row by row: each row (the value, or a panel's component) has its own
    /// ledger key, `<key><suffix>` (`#component1`). A component a person dismissed stays gone while a
    /// sibling still waits in review, and a component an open item or another import's fact holds
    /// gets no row, so it comes in once that one is gone. A single value keeps the resource's key.
    async fn pull_rows(
        &mut self,
        conn: &mut PgConnection,
        e: &Entry,
        rows: Vec<mapping::ObsRow>,
        key: &str,
        source_id: Uuid,
        sha: &str,
    ) -> Result<()> {
        let tail = format!("{}/{}", e.rtype(), resource_id(&e.resource));
        let reference = format!("{}/{tail}", self.bundle_key);
        let mut here = false;
        for row in rows {
            let row_key = format!("{key}{}", row.suffix);
            if ownhealth_core::dedup::pulled_before(&mut *conn, source_id, &row_key, self.profile.id).await? {
                self.skipped("duplicate");
                continue;
            }
            let (t, rf) = (format!("{tail}{}", row.suffix), format!("{reference}{}", row.suffix));
            if self.observation(&mut *conn, e, &row, &t, &rf).await? {
                here = true;
                ownhealth_core::dedup::record_pulled(
                    &mut *conn,
                    source_id,
                    &row_key,
                    sha,
                    self.document_id,
                    self.profile.id,
                )
                .await?;
            }
        }
        if here {
            self.tally.new += 1;
        } else {
            self.tally.duplicate += 1;
        }
        Ok(())
    }

    /// [`pull_key`], plus what the mapping read besides the resource. A medication named only by
    /// `medicationReference` maps from the Medication it points at, so its key carries that
    /// Medication's [`content_sha`], or `+unresolved` when the bundle does not hold it: a later pull
    /// that brings the Medication imports the request once, and an unchanged one stays a duplicate.
    fn ledger_key(&self, e: &Entry) -> String {
        let r = &e.resource;
        let key = pull_key(r);
        if !by_reference(r) {
            return key;
        }
        let reference = r["medicationReference"].get("reference").and_then(Value::as_str);
        match self.resolve_medication(e, reference) {
            Some(medication) => format!("{key}+{}", content_sha(medication)),
            None => format!("{key}+unresolved"),
        }
    }

    fn resolve_medication<'a>(&'a self, e: &'a Entry, reference: Option<&str>) -> Option<&'a Value> {
        let Some(index) = &self.smart_medications else {
            return self.index.resolve(reference);
        };
        let raw = reference?;
        if raw.starts_with('#') {
            return smart_medication::contained(&e.resource, raw);
        }
        let base = self.pull.as_ref()?.fhir_base?;
        let target = smart_medication::Reference::in_order(raw, base, e.full_url.as_deref(), &e.resource)?;
        match index.lookup(&target) {
            smart_medication::Match::Found(resource) => Some(resource),
            _ => None,
        }
    }

    /// The mapper's reading of a resource; None for a type with no table.
    fn map(&self, e: &Entry) -> Option<Mapped> {
        let r = &e.resource;
        let pid = self.profile.id;
        if let Some(screened) = mapping::archive_screen(r) {
            return Some(screened);
        }
        // A health log kind marked on a type mapped below (a symptom episode as an Observation).
        if ownhealth_core::health_log::kind_for_fhir(r).is_some_and(|k| k.fhir_marker.is_some()) {
            return mapping::health_log(r, None);
        }
        match e.rtype() {
            "Observation" => Some(mapping::observation(r)),
            "Condition" => Some(mapping::condition(r, pid)),
            "AllergyIntolerance" => Some(mapping::allergy(r, pid)),
            "Immunization" => Some(mapping::immunization(r, pid)),
            "Procedure" => Some(mapping::procedure(r, pid)),
            "Encounter" => Some(mapping::encounter(r, pid)),
            "MedicationStatement" | "MedicationRequest" => {
                let medication = r["medicationReference"]["reference"].as_str();
                Some(mapping::medication(r, pid, |reference| {
                    if reference == medication {
                        self.resolve_medication(e, reference)
                    } else {
                        self.index.resolve(reference)
                    }
                }))
            }
            "FamilyMemberHistory" => Some(mapping::family_member_history(r, pid)),
            "MedicationAdministration" if by_reference(r) => {
                let med = self.resolve_medication(e, r["medicationReference"]["reference"].as_str());
                mapping::health_log(r, med)
            }
            _ => mapping::health_log(r, None),
        }
    }

    /// Import one resource as `m` maps it. `key` is its ledger key in a pull (empty for a file).
    /// Says whether this import holds it now, for the ledger.
    async fn import_one(&mut self, conn: &mut PgConnection, e: &Entry, m: Option<Mapped>, key: &str) -> Result<Held> {
        let rid = resource_id(&e.resource);
        let tail = format!("{}/{rid}", e.rtype());
        let reference = format!("{}/{tail}", self.bundle_key);
        let held = |here: bool| if here { Held::Here } else { Held::Elsewhere };
        if matches!(m, None | Some(Mapped::Unmapped(_)))
            && self
                .source
                .pending(conn, self.profile.id, &tail, &e.resource, self.reviewed_ingest)
                .await?
        {
            self.skipped("duplicate");
            return Ok(Held::Elsewhere);
        }
        Ok(match m {
            // a pull groups the types with no table: one item per type once the run ends
            None if self.pull.is_some() => {
                self.group_unmapped(e, &reference, key);
                Held::Grouped
            }
            None => {
                self.queue_unmapped(conn, e, UNMAPPED_TYPE, &reference).await?;
                Held::Here
            }
            Some(Mapped::Unmapped(note)) => {
                self.queue_unmapped(conn, e, &note, &reference).await?;
                Held::Here
            }
            Some(Mapped::Skip(reason)) => {
                self.skipped(&format!("skip:{reason}"));
                Held::Here
            }
            // a pull imports Observations row by row instead ([`Self::pull_rows`])
            Some(Mapped::Observations(rows)) => {
                let mut here = true;
                for row in rows {
                    let (t, rf) = (format!("{tail}{}", row.suffix), format!("{reference}{}", row.suffix));
                    here &= self.observation(&mut *conn, e, &row, &t, &rf).await?;
                }
                held(here)
            }
            Some(Mapped::Record { record, checks }) => {
                held(self.record(conn, e, &record, checks, &tail, &reference).await?)
            }
            Some(Mapped::Family { member, checks }) => {
                held(self.family(conn, e, &member, checks, &tail, &reference).await?)
            }
            Some(Mapped::Log { spec, fields, labels }) => held(
                self.log_record(conn, e, spec, fields, labels, &tail, &reference)
                    .await?,
            ),
        })
    }

    async fn observation(
        &mut self,
        conn: &mut PgConnection,
        e: &Entry,
        row: &mapping::ObsRow,
        tail: &str,
        reference: &str,
    ) -> Result<bool> {
        let resource = &e.resource;
        let mut checks = row.checks.clone();
        let (skip, previous) = self
            .dedupe(
                conn,
                &ResourceIdentity {
                    table: "observation",
                    tail,
                    resource,
                    medicine: None,
                },
                &mut checks,
            )
            .await?;
        if skip {
            self.skipped("duplicate");
            return Ok(false);
        }
        let base_tail = tail.split('#').next().unwrap_or(tail);
        let (obs, norm_checks) = self.normalize(&mut *conn, row, resource, base_tail).await?;
        let names: BTreeSet<String> = checks.iter().map(|c| c.name.clone()).collect();
        checks.extend(norm_checks.into_iter().filter(|check| {
            !names.contains(&check.name)
                && !(self.reviewed_ingest && matches!(check.name.as_str(), "duplicate" | "conflict"))
        }));
        let allowance = if checks.iter().all(|c| c.ok) {
            "structured_valid"
        } else {
            "structured_partial"
        };
        let allowance = ownhealth_core::documents::extraction_allowance(self.reviewed_ingest, allowance);
        let src = self.src(reference, row.effective_at);
        let mut extra = Map::new();
        extra.insert("json_pointer".into(), json!(e.pointer));
        extra.insert("resource_type".into(), json!("Observation"));
        extra.insert("supersedes".into(), json!(previous.map(|p| p.to_string())));
        // committed, now or on accept, with the timing the row was judged with
        let timing = row
            .timing
            .unwrap_or_else(|| EffectiveTiming::unspecified(obs.effective_at));
        let result = route_fact(
            conn,
            RouteFact {
                provisional: resource.get("status").and_then(Value::as_str) == Some("preliminary"),
                extra_payload: Some(extra),
                timing: Some(timing),
                ..RouteFact::new(&obs, timing.precision(), &src, &checks, 1.0, allowance, self.identity)
            },
        )
        .await?;
        self.summary.count(&result);
        Ok(true)
    }

    /// Received codes win; lane A fills the derived layer (alias group, canonical unit) when it can.
    async fn normalize(
        &self,
        conn: &mut PgConnection,
        row: &mapping::ObsRow,
        resource: &Value,
        tail: &str,
    ) -> Result<(ObservationIn, Vec<Check>)> {
        // judged and stored with the timing the source sent: a dateTime keeps its offset, so its
        // local date is the date the row is judged and shown on
        let timing = row
            .timing
            .unwrap_or_else(|| EffectiveTiming::unspecified(Utc::now().fixed_offset()));
        let when = timing.at();
        let nonempty = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
        let received_loinc = nonempty(&row.loinc);
        let received_ucum = nonempty(&row.unit_ucum);
        let loinc_ok = mapping::loinc_valid(row.loinc.as_deref());
        // the resource's language, by the rule rederive reads it with
        let lang = normalize::resource_language(resource);
        let printed_unit = received_ucum.as_deref().or(row.printed_unit.as_deref());
        // judged on the value and bounds it stores: the received ones, of the range that applies
        let ctx = normalize::JudgingContext::new(timing, self.profile.sex_at_birth.as_deref(), self.profile.birth_date);
        let value_unit = normalize::units::unit_of(received_ucum.as_deref(), row.printed_unit.as_deref());
        let sent = sent_range(row, &ctx, value_unit.as_deref(), lang);
        let received = normalize::Received {
            value_num: row.value_num,
            value_cmp: row.value_cmp.clone(),
            value_code: row.value_code.clone(),
            ref_low: sent.low,
            ref_high: sent.high,
            printed_unit: row.printed_unit.clone(),
            value_ucum: received_ucum.clone(),
            bounds_unit: sent.unit.clone(),
            ref_applies: sent.applies.clone().filter(|a| !a.is_empty()).map(Value::Object),
            scale_conflict: sent.scale_conflict,
            unitless_bounds: sent.unitless_bounds,
            inactive: sent.inactive,
        };
        let normalized = normalize::normalize_received_row(
            &mut *conn,
            &normalize::RowIn {
                profile_id: self.profile.id,
                printed_name: &row.printed_name,
                printed_value: &row.printed_value,
                printed_unit,
                printed_range: sent.text.as_deref(),
                printed_flag: row.interpretation.as_deref(),
                timing,
                lang,
                specimen: None,
                provider: None,
                // the received LOINC and UCUM code are truth like the printed text: they drive the
                // derived layer (alias group, canonical value), not only the columns they land in
                loinc: received_loinc.as_deref(),
                method: None,
                document_id: Some(self.document_id),
            },
            &received,
        )
        .await;
        let normalized = normalized?;
        let (mut obs, mut checks) = (normalized.observation, normalized.checks);
        // the fields the importer owns, then the received codes
        obs.profile_id = self.profile.id;
        obs.category = row.category.clone();
        obs.source_kind = "clinical".into();
        obs.printed_name = row.printed_name.clone();
        obs.printed_value = row.printed_value.clone();
        obs.printed_unit = row.printed_unit.clone();
        obs.printed_ref_range = sent.text.clone();
        obs.value_num = row.value_num;
        obs.value_cmp = row.value_cmp.clone();
        obs.value_text = row.value_text.clone();
        obs.value_code = row.value_code.clone();
        obs.ref_low = sent.low;
        obs.ref_high = sent.high;
        obs.effective_at = when;
        obs.document_id = Some(self.document_id);
        obs.report_key = self.report_keys.get(tail).cloned();
        obs.sensitivity = mapping::sensitivity(resource);
        obs.fhir = Some(ownhealth_core::fhir::Received::new(resource.clone()));
        if received_loinc.is_some() {
            obs.loinc = received_loinc;
        }
        if !loinc_ok {
            // The mapping check already reports this malformed or missing code.
            checks.retain(|c| c.reason.as_deref() != Some("loinc_unknown"));
        }
        if received_ucum.is_some() {
            obs.unit_ucum = received_ucum;
        }
        // the flag is the one derived from the stored value and range, as rederive derives it; the
        // received interpretation stays as the printed flag, which consumers fall back to and which
        // raises flag_mismatch when it disagrees
        if loinc_ok {
            // A valid received code can stand alone outside the local cut. It cannot
            // verify a candidate group suggested by the printed name.
            checks.retain(|c| {
                c.ok || c.name == "loinc_identity" || !c.reason.as_deref().is_some_and(|r| NAME_RESOLUTION.contains(&r))
            });
        }
        if coded_smoking_status(&obs, resource, &row.suffix) {
            // a smoking status coded with an answer the calculators read is a value, not printed text
            // that failed to read as a result
            checks.retain(|c| c.ok || !(c.name == "value" && c.reason.as_deref() == Some("implausible")));
        }
        Ok((obs, checks))
    }

    async fn record(
        &mut self,
        conn: &mut PgConnection,
        e: &Entry,
        record: &RecordIn,
        mut checks: Vec<Check>,
        tail: &str,
        reference: &str,
    ) -> Result<bool> {
        let medicine = record_medicine(record, &e.resource);
        // Compare what review stores. Different invalid ends are equivalent if mapping drops both.
        let kept = record.common().fhir.as_ref().unwrap_or(&e.resource);
        let (skip, previous) = self
            .dedupe(
                conn,
                &ResourceIdentity {
                    table: record.table(),
                    tail,
                    resource: kept,
                    medicine,
                },
                &mut checks,
            )
            .await?;
        if skip {
            self.skipped("duplicate");
            return Ok(false);
        }
        let allowance = if checks.iter().all(|c| c.ok) {
            "structured_valid"
        } else {
            "structured_partial"
        };
        let allowance = ownhealth_core::documents::extraction_allowance(self.reviewed_ingest, allowance);
        let decision = auto_accept(1.0, &checks, allowance, self.identity, DEFAULT_THRESHOLD);
        let src = self.src(reference, record.common().effective_at);
        if decision.auto {
            add_record(conn, record, &SrcRef::New(src), RecordOptions::new("import")).await?;
            self.summary.accepted += 1;
            return Ok(true);
        }
        let mut payload = json!({
            "projection": "record",
            "record_kind": record.kind(),
            "record": record_json(record)?,
            "src": serde_json::to_value(&src)?,
            "supersedes": previous.map(|p| p.to_string()),
            "checks": serde_json::to_value(&checks)?,
            "identity": self.identity,
            "why_not": decision.why_not,
            "resource_type": e.rtype(),
            "json_pointer": e.pointer,
        });
        if record.kind() == "visit" && previous.is_some() {
            payload[FOLLOW_VISIT_EDITS] = json!(true);
        }
        create_item(
            conn,
            &ReviewItemIn {
                kind: "fhir_unmapped".into(),
                household_id: Some(self.profile.household_id),
                profile_id: Some(self.profile.id),
                document_id: Some(self.document_id),
                reasons: decision.reasons.clone(),
                row_conf: Some(1.0),
                payload,
                ..ReviewItemIn::default()
            },
        )
        .await?;
        self.summary.queued += 1;
        self.count(&decision.reasons);
        Ok(true)
    }
}

impl Run<'_> {
    /// Use the same issuer and revision checks as clinical records. A changed resource waits for review.
    #[allow(clippy::too_many_arguments)]
    async fn log_record(
        &mut self,
        conn: &mut PgConnection,
        e: &Entry,
        spec: &'static ownhealth_core::health_log::KindSpec,
        mut fields: Map<String, Value>,
        mut labels: Vec<String>,
        tail: &str,
        reference: &str,
    ) -> Result<bool> {
        let mut checks = Vec::new();
        let identity = ResourceIdentity {
            table: spec.table,
            tail,
            resource: &e.resource,
            medicine: dose_identity(&e.resource, &fields),
        };
        let (skip, previous) = self.dedupe(conn, &identity, &mut checks).await?;
        if skip {
            self.skipped("duplicate");
            return Ok(false);
        }
        let allowance = if checks.is_empty() {
            "structured_valid"
        } else {
            "structured_partial"
        };
        let allowance = ownhealth_core::documents::extraction_allowance(self.reviewed_ingest, allowance);
        let decision = auto_accept(1.0, &checks, allowance, self.identity, DEFAULT_THRESHOLD);
        let when = spec
            .when_fields
            .iter()
            .find_map(|f| fields.get(*f).and_then(Value::as_str))
            .and_then(|w| ownhealth_core::pyjson::parse_datetime(w).ok());
        let src = self.src(reference, when);
        if decision.auto {
            let mut opts = ownhealth_core::health_log::WriteOptions::new("import", false);
            opts.fhir = Some(e.resource.clone());
            ownhealth_core::health_log::add(conn, spec, self.profile.id, &fields, &labels, &SrcRef::New(src), &opts)
                .await?;
            self.summary.accepted += 1;
            return Ok(true);
        }
        // Review visibility and document access both read record.sensitivity.
        if let Some(id) = previous
            && let Some(row) = ownhealth_core::health_log::get(conn, spec, self.profile.id, id, true).await?
        {
            labels.extend(ownhealth_core::health_log::row_labels(&row));
            labels.sort();
            labels.dedup();
        }
        fields.insert("sensitivity".into(), json!(labels));
        fields.insert("fhir".into(), e.resource.clone());
        create_item(
            conn,
            &ReviewItemIn {
                kind: "fhir_unmapped".into(),
                household_id: Some(self.profile.household_id),
                profile_id: Some(self.profile.id),
                document_id: Some(self.document_id),
                reasons: decision.reasons.clone(),
                row_conf: Some(1.0),
                payload: json!({
                    "projection": "health_log",
                    "record_kind": spec.kind,
                    "record": fields,
                    "src": serde_json::to_value(&src)?,
                    "supersedes": previous,
                    "checks": checks,
                    "identity": self.identity,
                    "why_not": decision.why_not,
                    "resource_type": e.rtype(),
                    "json_pointer": e.pointer,
                }),
                ..ReviewItemIn::default()
            },
        )
        .await?;
        self.summary.queued += 1;
        self.count(&decision.reasons);
        Ok(true)
    }
}

fn dose_identity<'a>(resource: &Value, fields: &'a Map<String, Value>) -> Option<(&'a str, Option<&'a str>)> {
    if resource["resourceType"] == "MedicationAdministration" && by_reference(resource) {
        return fields.get("medicine")?.as_str().map(|name| (name, None));
    }
    None
}

/// A held health log record becomes a record: the reviewer's edits are field changes.
async fn accept_log_item(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    edits: Option<&Value>,
) -> Result<Vec<Uuid>> {
    let payload = &item.payload;
    let spec = payload
        .get("record_kind")
        .and_then(Value::as_str)
        .and_then(ownhealth_core::health_log::kind)
        .ok_or_else(|| Error::Review("the held record has no known kind".into()))?;
    let profile_id = item
        .profile_id
        .ok_or_else(|| Error::Review("the held record has no profile".into()))?;
    use ownhealth_core::health_log as log;
    let mut fields = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut labels = log::row_labels(&fields);
    fields.shift_remove("sensitivity");
    let received = fields.shift_remove("fhir");
    let original = fields.clone();
    if let Some(Value::Object(e)) = edits {
        // Local identifiers from an untrusted bundle or review edit cannot set a profile link.
        if spec.link_fields().iter().any(|link| e.contains_key(link.root())) {
            return Err(Error::Review("Add links from the health log after import.".into()));
        }
        fields.extend(e.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    let src = SrcRef::New(held_src(payload, user_id)?);
    lock_versions(conn, profile_id).await?;
    let version = held_version(
        conn,
        item,
        user_id,
        spec.table,
        received.as_ref(),
        received.as_ref().and_then(|r| dose_identity(r, &original)),
        original != fields,
    )
    .await?;
    let mut opts = log::WriteOptions::new("person", false);
    opts.fhir = received;
    let committed = match version {
        Version::Unchanged => return Ok(Vec::new()),
        Version::New => log::add(conn, spec, profile_id, &fields, &labels, &src, &opts).await?,
        Version::Changed(id) => {
            // A later export may omit security labels. Keep those of the earlier version.
            let previous = log::get(conn, spec, profile_id, id, true)
                .await?
                .ok_or_else(|| Error::Review("The earlier version is no longer available.".into()))?;
            labels.extend(log::row_labels(&previous));
            // A local retraction is final for that version. Only explicit approval can
            // restore the newly received administration as a separate record.
            if previous["status"] == "retracted" {
                return Ok(vec![
                    log::add(conn, spec, profile_id, &fields, &labels, &src, &opts)
                        .await?
                        .id,
                ]);
            }
            log::correct(
                conn,
                spec,
                profile_id,
                id,
                &fields,
                Some(&labels),
                &src,
                &opts,
                "updated at the source",
            )
            .await?
        }
    };
    Ok(vec![committed.id])
}

impl Run<'_> {
    /// A relative (v0.3): auto-accepted under the same rule as records, held in review otherwise.
    async fn family(
        &mut self,
        conn: &mut PgConnection,
        e: &Entry,
        member: &MemberIn,
        mut checks: Vec<Check>,
        tail: &str,
        reference: &str,
    ) -> Result<bool> {
        let (skip, previous) = self
            .dedupe(
                conn,
                &ResourceIdentity {
                    table: family::TABLE,
                    tail,
                    resource: &e.resource,
                    medicine: None,
                },
                &mut checks,
            )
            .await?;
        if skip {
            self.skipped("duplicate");
            return Ok(false);
        }
        let allowance = if checks.iter().all(|c| c.ok) {
            "structured_valid"
        } else {
            "structured_partial"
        };
        let allowance = ownhealth_core::documents::extraction_allowance(self.reviewed_ingest, allowance);
        let decision = auto_accept(1.0, &checks, allowance, self.identity, DEFAULT_THRESHOLD);
        let src = self.src(reference, None);
        if decision.auto {
            family::add(conn, member, &SrcRef::New(src), "import", None, None).await?;
            self.summary.accepted += 1;
            return Ok(true);
        }
        let mut payload = json!({
            "projection": "family_member",
            "member": serde_json::to_value(member)?,
            "src": serde_json::to_value(&src)?,
            "supersedes": previous.map(|p| p.to_string()),
            "checks": serde_json::to_value(&checks)?,
            "identity": self.identity,
            "why_not": decision.why_not,
            "resource_type": e.rtype(),
            "json_pointer": e.pointer,
        });
        // A relative the mapper read under 1.0.4's checks is approved under them too.
        if !member.queued_before_dates {
            payload[VITAL_DATES] = json!(true);
        }
        // every relative this release maps has had its onsets weighed (a late one is dropped and flagged)
        payload[ONSET_LIMIT] = json!(true);
        create_item(
            conn,
            &ReviewItemIn {
                kind: "fhir_unmapped".into(),
                household_id: Some(self.profile.household_id),
                profile_id: Some(self.profile.id),
                document_id: Some(self.document_id),
                reasons: decision.reasons.clone(),
                row_conf: Some(1.0),
                payload,
                ..ReviewItemIn::default()
            },
        )
        .await?;
        self.summary.queued += 1;
        self.count(&decision.reasons);
        Ok(true)
    }
}

/// A FHIR id ([A-Za-z0-9\-.]{1,64}).
pub(crate) fn fhir_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

/// A medication that names its medicine only through `medicationReference`: the mapper reads the
/// Medication it points at (`mapping::medication`).
pub(crate) fn by_reference(r: &Value) -> bool {
    matches!(
        r.get("resourceType").and_then(Value::as_str),
        Some("MedicationStatement" | "MedicationRequest" | "MedicationAdministration")
    ) && r.get("medicationCodeableConcept").is_none_or(Value::is_null)
        && truthy(r.get("medicationReference"))
}

/// Whether the mapper read `m` as sensitive: a record's or a relative's own tags. An Observation's
/// tags are its resource's `meta.security`, which [`Run::one`] reads for every entry.
fn mapped_sensitive(m: Option<&Mapped>) -> bool {
    match m {
        Some(Mapped::Record { record, .. }) => !record.common().sensitivity.is_empty(),
        Some(Mapped::Family { member, .. }) => !member.sensitivity.is_empty(),
        Some(Mapped::Log { spec, labels, .. }) => !labels.is_empty() || !spec.forced_labels.is_empty(),
        _ => false,
    }
}

/// `record.model_dump(mode="json")`.
pub fn record_json(record: &RecordIn) -> Result<Value> {
    Ok(match record {
        RecordIn::Condition(r) => serde_json::to_value(r)?,
        RecordIn::Medication(r) => serde_json::to_value(r)?,
        RecordIn::Allergy(r) => serde_json::to_value(r)?,
        RecordIn::Immunization(r) => serde_json::to_value(r)?,
        RecordIn::Procedure(r) => serde_json::to_value(r)?,
        RecordIn::Visit(r) => serde_json::to_value(r)?,
    })
}

// ----------------------------------------------------------- review accept ----

fn record_medicine<'a>(record: &'a RecordIn, resource: &Value) -> Option<(&'a str, Option<&'a str>)> {
    match record {
        RecordIn::Medication(m) if by_reference(resource) => Some((m.name.as_str(), m.code.as_deref())),
        _ => None,
    }
}

// Older items keep their saved targets, even when a later edit superseded them.
const FOLLOW_VISIT_EDITS: &str = "follow_visit_edits";

async fn held_version(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    table: &'static str,
    received: Option<&Value>,
    medicine: Option<(&str, Option<&str>)>,
    edited: bool,
) -> Result<Version> {
    if let Some(old) = item.payload.get("supersedes").and_then(Value::as_str) {
        let saved = Uuid::parse_str(old).map_err(|e| Error::Invalid(e.to_string()))?;
        let current = if table == "encounter" && item.payload[FOLLOW_VISIT_EDITS] == true {
            visit_correction_target(conn, item, user_id, saved).await?
        } else {
            saved
        };
        return Ok(Version::Changed(current));
    }
    let Some(resource) = received else {
        return Ok(Version::New);
    };
    let Some(resource_type) = resource["resourceType"].as_str() else {
        return Ok(Version::New);
    };
    let identity = ResourceIdentity {
        table,
        tail: &format!("{resource_type}/{}", resource_id(resource)),
        resource,
        medicine,
    };
    reviewed_version(conn, item, user_id, &identity, edited).await
}

/// Follow only manual successors. A newer imported Encounter has its own upstream version
/// and must get its own review decision.
async fn visit_correction_target(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    saved: Uuid,
) -> Result<Uuid> {
    let conflict = || Error::Lifecycle("the visit correction target is no longer available".into());
    let (Some(profile), Some(household)) = (item.profile_id, item.household_id) else {
        return Err(conflict());
    };
    let permission = ownhealth_core::access::lock_own_permission(
        conn,
        &ownhealth_core::access::Principal::session(user_id, household),
        profile,
    )
    .await?;

    // Filter the lineage's snapshot status so the lock returns the target even if its status
    // changed while we waited. A fresh snapshot can then see a newly committed manual successor.
    let (target, sensitive, source) = loop {
        let targets: Vec<(Uuid, bool, Option<Uuid>, String)> = sqlx::query_as(
            "with recursive lineage(id, status) as (
                select id, status from encounter where id = $1 and profile_id = $2
                union all
                select e.id, e.status from lineage l
                join encounter e on e.supersedes = l.id and e.profile_id = $2
                join src s on s.id = e.src_id and s.kind = 'manual'
                where l.status = 'superseded'
             )
             select e.id, cardinality(e.sensitivity) > 0, s.document_id, e.status
             from lineage l join encounter e on e.id = l.id join src s on s.id = e.src_id
             where l.status in ('current', 'provisional') for update of e",
        )
        .bind(saved)
        .bind(profile)
        .fetch_all(&mut *conn)
        .await?;
        let [(target, sensitive, source, status)] = targets.as_slice() else {
            return Err(conflict());
        };
        match status.as_str() {
            "superseded" => continue,
            "current" | "provisional" => break (*target, *sensitive, *source),
            _ => return Err(conflict()),
        }
    };
    if !permission.has("read:records") || sensitive && !permission.may_read_sensitive("read:records") {
        return Err(conflict());
    }
    if let Some(source) = source
        && !ownhealth_core::documents::file_opens(conn, &permission, source).await?
    {
        return Err(conflict());
    }
    Ok(target)
}

/// A held record becomes a record (a correction when it changed upstream). A resource we do not
/// project cannot be accepted: it stays stored, and the person dismisses the item.
async fn accept_fhir_item(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    edits: Option<&Value>,
) -> Result<Vec<Uuid>> {
    let payload = &item.payload;
    if payload.get("projection").and_then(Value::as_str) == Some("family_member") {
        return accept_family_item(conn, item, user_id, edits).await;
    }
    if payload.get("projection").and_then(Value::as_str) == Some("health_log") {
        return accept_log_item(conn, item, user_id, edits).await;
    }
    if payload.get("projection").and_then(Value::as_str) != Some("record") {
        return Err(Error::Review(
            "stored, not projected: this resource type has no table yet; dismiss the item".into(),
        ));
    }
    let kind = payload
        .get("record_kind")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Review("the held record has no kind".into()))?;
    let mut data = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let received = data.clone();
    // a reviewer edits columns, never the resource itself
    if let Some(Value::Object(e)) = edits {
        data.extend(
            e.iter()
                .filter(|(k, _)| k.as_str() != "fhir")
                .map(|(k, v)| (k.clone(), v.clone())),
        );
    }
    let edited = data != received;
    // Compare both endpoints with the last saved pair, after applying only the supplied edits
    // (including explicit clears). Only an untouched legacy range may be repaired automatically.
    let range_edited = ownhealth_core::date_range::fields(kind)
        .is_some_and(|(start, end)| [start, end].iter().any(|key| data.get(*key) != received.get(*key)));
    let mut record = RecordIn::parse_json(kind, Value::Object(data))?;
    let dropped = if range_edited {
        None
    } else {
        mapping::reversed_end_check(&mut record)
    };
    record.validate()?;
    // a visit whose period was edited: the stored resource carries the edited period, so the export
    // never says a date the visit's columns do not
    if let RecordIn::Visit(v) = &mut record
        && range_edited
    {
        let period = ownhealth_core::fhir::encounter(v)["period"].clone();
        if let Some(Value::Object(resource)) = v.common.fhir.as_mut() {
            resource.insert("period".into(), period);
        }
    }
    let src = SrcRef::New(held_src(payload, user_id)?);
    lock_versions(conn, record.common().profile_id).await?;
    let received = received.get("fhir");
    let version = held_version(
        conn,
        item,
        user_id,
        record.table(),
        received,
        received.and_then(|resource| record_medicine(&record, resource)),
        edited,
    )
    .await?;
    let committed = match version {
        Version::Unchanged => return Ok(Vec::new()),
        Version::Changed(old) => supersede_record(conn, old, &record, &src, "person", "updated at the source").await?,
        Version::New => add_record(conn, &record, &src, RecordOptions::new("person")).await?,
    };
    if let Some(check) = dropped {
        sqlx::query(
            "update review_item set payload = jsonb_set(payload, '{checks}', \
             coalesce(payload->'checks', '[]'::jsonb) || $1::jsonb) where id = $2",
        )
        .bind(serde_json::to_value([check])?)
        .bind(item.id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(vec![committed.id])
}

fn held_src(payload: &Value, user_id: Uuid) -> Result<SrcIn> {
    let mut src = payload
        .get("src")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    src.insert("actor_kind".into(), json!("user"));
    src.insert("actor_id".into(), json!(user_id.to_string()));
    serde_json::from_value::<SrcIn>(Value::Object(src))
        .map_err(|e| Error::Invalid(e.to_string()))?
        .validate()
}

/// Marks a held relative queued by a release that checks birth and death dates together. Approval
/// of an item without it applies the checks of the release that queued it, or, for a relative the
/// mapper read under 1.0.4's checks, those checks.
const VITAL_DATES: &str = "vital_dates";

/// Marks a held relative queued by a release that weighs each age at onset against the relative's
/// age. 1.0.5 wrote `vital_dates` without this check, so its items keep their onsets as they came.
const ONSET_LIMIT: &str = "onset_limit";

/// A held relative becomes a family_member version (a correction when it changed upstream).
async fn accept_family_item(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    edits: Option<&Value>,
) -> Result<Vec<Uuid>> {
    let payload = &item.payload;
    let mut data = payload
        .get("member")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let received = data.clone();
    // An item queued before this release is approved under the checks it was queued with.
    let queued_before_dates = payload.get(VITAL_DATES).is_none();
    let mut recorded_death_age = None;
    let marking_living = edits.and_then(|fields| fields.get("deceased")) == Some(&Value::Bool(false));
    // a reviewer edits columns, never the resource itself
    if let Some(Value::Object(e)) = edits {
        let mut take_recorded_death_age = |data: &mut serde_json::Map<String, Value>| {
            if !e.contains_key("death_age") && recorded_death_age.is_none() {
                recorded_death_age = data
                    .shift_remove("death_age")
                    .and_then(|v| v.as_i64())
                    .and_then(|v| i32::try_from(v).ok());
            }
        };
        if marking_living {
            for field in ["death_age", "death_date", "death_precision", "death_place"] {
                if !e.contains_key(field) {
                    data.shift_remove(field);
                }
            }
        }
        // Such an item keeps its recorded death age through a birth edit, as that release did; only
        // a death date, which it never had, weighs the age against the dates.
        if e.contains_key("born_year") && !e.contains_key("born_date") && e.get("born_year") != data.get("born_year") {
            data.shift_remove("born_date");
            data.shift_remove("born_precision");
            if !queued_before_dates {
                take_recorded_death_age(&mut data);
            }
        }
        if e.contains_key("born_date") && e.get("born_date") != data.get("born_date") {
            if !e.contains_key("born_year") {
                data.shift_remove("born_year");
            }
            data.shift_remove("born_precision");
            if !queued_before_dates {
                take_recorded_death_age(&mut data);
            }
        }
        if e.contains_key("death_date") && e.get("death_date") != data.get("death_date") {
            data.shift_remove("death_precision");
            take_recorded_death_age(&mut data);
        }
        if marking_living {
            recorded_death_age = None;
        }
        data.extend(
            e.iter()
                .filter(|(k, _)| k.as_str() != "fhir")
                .map(|(k, v)| (k.clone(), v.clone())),
        );
    }
    let edited = data != received;
    if edited {
        data.shift_remove("fhir");
    }
    let mut member: MemberIn =
        serde_json::from_value(Value::Object(data)).map_err(|e| Error::Invalid(e.to_string()))?;
    member.queued_before_dates = queued_before_dates;
    member.queued_before_onset_limit = payload.get(ONSET_LIMIT).is_none();
    member.from_file = true;
    let member = if recorded_death_age.is_some() {
        member.normalized_with_recorded_death_age(recorded_death_age)?
    } else {
        member.normalized()?
    };
    if marking_living && member.deceased {
        return Err(Error::Invalid(
            "Clear the death details to mark this relative as living.".into(),
        ));
    }
    let src = SrcRef::New(held_src(payload, user_id)?);
    ownhealth_core::access::lock_profile_for_update(&mut *conn, member.profile_id).await?;
    lock_versions(conn, member.profile_id).await?;
    let version = held_version(conn, item, user_id, family::TABLE, received.get("fhir"), None, edited).await?;
    let committed = match version {
        Version::Unchanged => return Ok(Vec::new()),
        Version::Changed(old) => {
            family::supersede(
                conn,
                old,
                &member,
                &src,
                "person",
                "updated at the source",
                family::LinkChange::Keep,
            )
            .await?
        }
        Version::New => family::add(conn, &member, &src, "person", None, None).await?,
    };
    Ok(vec![committed.id])
}

pub(crate) fn accept_fhir_boxed<'c>(
    conn: &'c mut PgConnection,
    item: &'c ReviewItem,
    user_id: Uuid,
    edits: Option<&'c Value>,
) -> BoxFuture<'c, Result<Vec<Uuid>>> {
    Box::pin(accept_fhir_item(conn, item, user_id, edits))
}

/// The reference range a FHIR row is judged and stored with: the one `normalize::pick_sent_range_in`
/// picks of the ranges its part of the resource sent, for the profile on the row's date.
fn sent_range(
    row: &mapping::ObsRow,
    ctx: &normalize::JudgingContext,
    value_unit: Option<&str>,
    lang: &str,
) -> mapping::SentRange {
    normalize::pick_sent_range_in(&row.ref_ranges, ctx, value_unit, lang)
}

#[cfg(test)]
mod inherit_tests {
    use super::*;

    /// A labelled Bundle hands each entry its sensitivity labels once per code, never its whole
    /// `meta.security` list, and only their system and code: a Bundle with thousands of labels, or
    /// with one huge label, costs each entry a few short codings.
    #[test]
    fn a_bundle_hands_each_entry_only_its_distinct_sensitivity_labels() {
        let mut security: Vec<Value> = (0..3000)
            .map(|i| json!({"system": format!("urn:x:{i}"), "code": format!("X{i}")}))
            .collect();
        // the first PSY carries a 64 KiB display: an entry must not take a copy of it
        security.push(json!({"system": "urn:big", "code": "PSY", "display": "x".repeat(64 * 1024)}));
        for i in 0..500 {
            security.push(json!({"system": format!("urn:dup:{i}"), "code": "PSY"}));
        }
        security.push(json!({"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV"}));
        let entries: Vec<Value> = (0..200)
            .map(|i| json!({"resource": {"resourceType": "Observation", "id": format!("o{i}")}}))
            .collect();
        let bundle =
            json!({"resourceType": "Bundle", "type": "collection", "meta": {"security": security}, "entry": entries});
        let out = read(&serde_json::to_vec(&bundle).expect("bundle as bytes"), false).expect("a valid Bundle");
        assert_eq!(out.labelled_bundles, 1);
        assert_eq!(out.entries.len(), 200);
        for e in &out.entries {
            let own = e.resource["meta"]["security"]
                .as_array()
                .expect("an entry of a labelled Bundle has labels");
            let codes: Vec<&str> = own.iter().filter_map(|l| l["code"].as_str()).collect();
            assert_eq!(codes, ["PSY", "HIV"], "entry {} got {} labels", e.pointer, own.len());
            let act = "http://terminology.hl7.org/CodeSystem/v3-ActCode";
            assert_eq!(
                own,
                &[
                    json!({"system": act, "code": "PSY"}),
                    json!({"system": act, "code": "HIV"})
                ]
            );
            assert_eq!(mapping::sensitivity(&e.resource), ["mental_health", "sexual_health"]);
        }
    }

    /// A Bundle marked only with our exact tags (no HL7 label) hands them to each entry, so an
    /// entry is never imported less private than its Bundle; a tag we do not know travels too.
    #[test]
    fn a_bundle_hands_each_entry_its_exact_sensitivity_tags() {
        let tag = |code: &str| json!({"system": family::SENSITIVITY_TAG, "code": code});
        let bundle = json!({"resourceType": "Bundle", "type": "collection",
        "meta": {"tag": [tag("mental_health"), tag("mental_health"), {"system": "urn:other", "code": "x"}]},
        "entry": [
            {"resource": {"resourceType": "Condition", "id": "c1"}},
            {"resource": {"resourceType": "Condition", "id": "c2",
                "meta": {"tag": [tag("reproductive")]}}}
        ]});
        let out = read(&serde_json::to_vec(&bundle).expect("bundle as bytes"), false).expect("a valid Bundle");
        assert_eq!(out.labelled_bundles, 1);
        assert_eq!(mapping::sensitivity(&out.entries[0].resource), ["mental_health"]);
        assert_eq!(out.entries[0].resource["meta"]["tag"], json!([tag("mental_health")]));
        assert_eq!(
            mapping::sensitivity(&out.entries[1].resource),
            ["mental_health", "reproductive"]
        );
        let newer = json!({"resourceType": "Bundle", "type": "collection",
            "meta": {"tag": [tag("from_a_newer_export")]},
            "entry": [{"resource": {"resourceType": "Condition", "id": "c3"}}]});
        let out = read(&serde_json::to_vec(&newer).expect("bundle as bytes"), false).expect("a valid Bundle");
        let (_, unknown) = ownhealth_core::fhir::local::exported_sensitivity(&out.entries[0].resource);
        assert_eq!(unknown, ["from_a_newer_export"]);
    }

    /// Each scope keeps its own sensitivity: a Bundle's exact `reproductive` tag does not hide an
    /// entry's own HL7 SEX label (sexual health), and an entry keeps the Bundle's tag too.
    #[test]
    fn an_inherited_tag_never_hides_an_entry_label() {
        let tag = |code: &str| json!({"system": family::SENSITIVITY_TAG, "code": code});
        let bundle = json!({"resourceType": "Bundle", "type": "collection",
        "meta": {"tag": [tag("reproductive")]},
        "entry": [{"resource": {"resourceType": "Condition", "id": "c1",
            "meta": {"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "SEX"}]}}}]});
        let out = read(&serde_json::to_vec(&bundle).expect("bundle as bytes"), false).expect("a valid Bundle");
        assert_eq!(
            mapping::sensitivity(&out.entries[0].resource),
            ["reproductive", "sexual_health"]
        );
    }

    /// An unknown code under our tag system fails closed: a Bundle with only that tag and no entry
    /// still counts as labelled, so its file is sensitive.
    #[test]
    fn a_bundle_with_only_an_unknown_tag_counts_as_labelled() {
        let bundle = json!({"resourceType": "Bundle", "type": "collection",
            "meta": {"tag": [{"system": family::SENSITIVITY_TAG, "code": "from_a_newer_export"}]}});
        let out = read(&serde_json::to_vec(&bundle).expect("bundle as bytes"), false).expect("a valid Bundle");
        assert_eq!(out.labelled_bundles, 1);
        assert!(out.entries.is_empty());
    }

    /// Many distinct unknown codes on a Bundle cost each entry one copied code, not all of them:
    /// the entry is still held (it carries an unknown code), and its tags stay bounded.
    #[test]
    fn many_unknown_bundle_tags_copy_a_bounded_set() {
        let mut tags: Vec<Value> = (0..2000)
            .map(|i| json!({"system": family::SENSITIVITY_TAG, "code": format!("newer_{i}")}))
            .collect();
        tags.push(json!({"system": family::SENSITIVITY_TAG, "code": "mental_health"}));
        let entries: Vec<Value> = (0..20)
            .map(|i| json!({"resource": {"resourceType": "Condition", "id": format!("c{i}")}}))
            .collect();
        let bundle = json!({"resourceType": "Bundle", "type": "collection", "meta": {"tag": tags}, "entry": entries});
        let out = read(&serde_json::to_vec(&bundle).expect("bundle as bytes"), false).expect("a valid Bundle");
        assert_eq!(out.labelled_bundles, 1);
        for e in &out.entries {
            let own = e.resource["meta"]["tag"].as_array().expect("tags");
            assert!(own.len() <= 4, "entry {} got {} tags", e.pointer, own.len());
            let (known, unknown) = ownhealth_core::fhir::local::exported_sensitivity(&e.resource);
            assert_eq!(known, ["mental_health"]);
            assert_eq!(unknown, ["newer_0"]);
        }
    }
}
