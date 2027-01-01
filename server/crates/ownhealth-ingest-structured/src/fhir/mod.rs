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
//!   by type, id, version and content ([`LedgerKey`]; and the Medication's sha for a medicine named
//!   only by reference), and skips what the source sent before; its unmapped resources become one
//!   `fhir_unmapped_summary` item per type (connectors.md 6.2).

pub mod mapping;
pub(crate) mod smart_medication;
pub mod synthetic;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, FixedOffset, Utc};
use futures::future::BoxFuture;
use ownhealth_core::acceptance::{Check, DEFAULT_THRESHOLD, auto_accept};
use ownhealth_core::access::{Permission, Profile, get_profile};
use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::documents::DigestKey;
use ownhealth_core::family::{self, MemberIn};
use ownhealth_core::fhir::versions::{
    ImportSource, Kept, ResourceIdentity, Version, asked_after_withdrawal, left_with_its_file, lock_versions,
    resource_versions, reviewed_version, withdrawn_versions,
};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::lifecycle::labels_added;
use ownhealth_core::observations::{EffectiveTiming, ObservationIn, keep_labels};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record, supersede_record_from_source};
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

pub const RECHECK_UNAVAILABLE: &str = "This item has insufficient saved FHIR content for a new check.";

/// Recheck a held Observation without changing the item, source ledger or accepted facts.
pub async fn recheck_observation(conn: &mut PgConnection, item: &ReviewItem, permission: &Permission) -> Result<Value> {
    use ownhealth_core::fhir::versions::observation_tail;

    let unavailable = || Error::Review(RECHECK_UNAVAILABLE.into());
    if item.kind != "candidate_row" || item.status != "open" {
        return Err(unavailable());
    }
    let profile_id = item.profile_id.ok_or_else(unavailable)?;
    let document_id = item.document_id.ok_or_else(unavailable)?;
    if permission.profile.id != profile_id {
        return Err(unavailable());
    }
    let src = &item.payload["src"];
    if src["kind"] != "fhir_import"
        || src["profile_id"] != json!(profile_id)
        || src["document_id"] != json!(document_id)
    {
        return Err(unavailable());
    }
    let resource = &item.payload["observation"]["fhir"];
    if resource["resourceType"] != "Observation" {
        return Err(unavailable());
    }
    let reference = src["import_ref"].as_str().ok_or_else(unavailable)?;
    let tail = observation_tail(reference, src["fhir_bundle_key"].as_str(), resource).ok_or_else(unavailable)?;
    let Mapped::Observations(rows) = mapping::observation(resource) else {
        return Err(unavailable());
    };
    let base = format!("Observation/{}", resource_id(resource));
    let suffix = tail.strip_prefix(&base).ok_or_else(unavailable)?;
    let mut row = rows
        .into_iter()
        .find(|row| row.suffix == suffix)
        .ok_or_else(unavailable)?;
    // A missing measurement time must not move each time a person checks the item.
    if row.timing.is_none() {
        row.timing = item.payload["observation"]["effective_at"]
            .as_str()
            .and_then(|at| ownhealth_core::pyjson::parse_datetime(at).ok())
            .map(EffectiveTiming::unspecified);
    }
    let timing = row.timing.ok_or_else(unavailable)?;
    let basis: Option<normalize::RefBasis> =
        serde_json::from_value(item.payload["observation"]["ref_basis"].clone()).map_err(|_| unavailable())?;
    if basis.as_ref().is_some_and(|basis| basis.unit_cleared) {
        // Do not fall back to the original display unit after an explicit clear.
        row.printed_unit = None;
    }
    let source = normalize::ValueSource::new(true, Some(resource), Some(reference), row.loinc.as_deref())
        .with_carried_ucum(basis.as_ref());
    // a reviewer without read:sensitive for the result's category gets the checks of a judgement
    // made as if no pregnancy were recorded: a flag check depends on the range picked too
    let held = &item.payload["observation"];
    let category = held["category"].as_str().unwrap_or("laboratory");
    let reads_sensitive = permission.may_read_sensitive(ownhealth_core::observations::category_scope(category));
    let (_, normalized) = normalize_observation(
        conn,
        &permission.profile,
        document_id,
        source,
        &row,
        resource,
        Some(permission),
        reads_sensitive,
    )
    .await?;
    let mut checks = row.checks.clone();
    let mapped_names: BTreeSet<_> = checks.iter().map(|check| check.name.clone()).collect();
    checks.extend(
        normalized
            .into_iter()
            .filter(|check| !mapped_names.contains(&check.name)),
    );
    let fresh_names: BTreeSet<_> = checks.iter().map(|check| check.name.clone()).collect();
    let original: Vec<Check> = serde_json::from_value(item.payload["checks"].clone()).map_err(|_| unavailable())?;
    checks.extend(original.into_iter().filter(|check| {
        matches!(check.name.as_str(), "identity" | "upstream_version") && !fresh_names.contains(&check.name)
    }));
    let identity_reason = match item.payload["identity"].as_str() {
        Some("mismatch") => Some("identity_mismatch"),
        Some("missing") => Some("identity_missing"),
        _ => None,
    };
    if let Some(reason) = identity_reason
        && !checks
            .iter()
            .any(|check| !check.ok && check.reason.as_deref() == Some(reason))
    {
        checks.push(Check::fail("identity", reason));
    }
    // Old items can name a revision target without carrying the upstream_version check.
    if item.payload["supersedes"].as_str().is_some() && !checks.iter().any(|check| check.name == "upstream_version") {
        checks.push(Check::fail("upstream_version", "conflict"));
    }
    // Comparison details can name accepted facts outside the reviewer's read scopes.
    for check in &mut checks {
        if matches!(check.name.as_str(), "duplicate" | "conflict") {
            check.detail = None;
        }
    }
    // a reviewer without read:sensitive for the result's category gets no range check that a
    // recorded pregnancy decides, as the item itself shows them none (issue 432)
    if !reads_sensitive
        && normalize::pregnancy_band_could_judge(
            held["printed_ref_range"].as_str(),
            basis.as_ref(),
            permission.profile.sex_at_birth.as_deref(),
        )
    {
        checks.retain(|check| check.name != "range");
    }
    Ok(json!({
        "checks": checks,
        "reasons": ownhealth_core::acceptance::failed_reasons(&checks),
        "effective_at": timing.at(),
        "effective_precision": timing.precision().as_str(),
    }))
}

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
    // gate: labels, a Bundle's category labels and our exact tags pass to its entries; a relative's
    // restriction is its own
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
        run: None,
    }
}

/// The reason of an import that saved nothing because the file was imported before.
pub(crate) const ALREADY_IMPORTED: &str = "already_imported";

/// The answer for a file that was imported before: the counts of that import, marked as a repeat. A
/// retry of the job that saved the entries never shows it ([`crate::jobs::keep_result`]).
pub(crate) fn repeat_of(done: &Value) -> ImportSummary {
    let mut summary = summary_from(done);
    summary.reasons.insert(ALREADY_IMPORTED.into(), 1);
    summary
}

/// A FHIR/IPS bundle (json or ndjson) already stored as a blob.
pub async fn import_fhir(conn: &mut PgConnection, blobs: &BlobStore, document_id: Uuid) -> Result<ImportSummary> {
    import_fhir_for_profile(conn, blobs, document_id, None).await
}

/// A document's profile, blob sha256 (hex), mime, filename and whether it was imported, read
/// before the locks.
type DocHint = (Option<Uuid>, String, String, Option<String>, bool);

pub(crate) async fn import_fhir_for_profile(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    reviewed: Option<(Uuid, bool)>,
) -> Result<ImportSummary> {
    let approved_profile = reviewed.map(|(profile, _)| profile);
    // Read and parse the file before the locks: a large bundle must not hold the household's
    // history head while it parses (#305 review, finding 9). The locked row is checked against it.
    let hint: Option<DocHint> = sqlx::query_as(
        "select profile_id, encode(blob_sha256, 'hex'), mime, filename, flags ? 'import' from document where id = $1",
    )
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?;
    let prepared = match hint {
        Some((Some(profile), sha, mime, filename, false)) => {
            let ndjson = reviewed.map_or_else(|| is_ndjson(&mime, filename.as_deref()), |(_, ndjson)| ndjson);
            match blobs.get_bytes(BlobOwner::Profile(profile), &sha) {
                Ok(bytes) => read(&bytes, ndjson).ok().map(|file| (profile, sha, ndjson, file)),
                Err(_) => None,
            }
        }
        _ => None,
    };
    lock_family_history_of_document(&mut *conn, document_id).await?;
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
        return Ok(repeat_of(done)); // the same bytes uploaded again, or another run of this import
    }
    if approved_profile.is_some() {
        ownhealth_core::documents::mark_reviewed_ingest(&mut *conn, document_id).await?;
    }
    let profile_id =
        profile_id.ok_or_else(|| Error::Invalid("assign the document to a profile before importing it".into()))?;
    let profile = get_profile(&mut *conn, profile_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("unknown profile {profile_id}")))?;
    // the file read before the locks, when the document still holds the same bytes on the same
    // profile; otherwise it is read again here
    let ndjson = reviewed.map_or_else(|| is_ndjson(&mime, filename.as_deref()), |(_, ndjson)| ndjson);
    let file = match prepared {
        Some((profile, prepared_sha, prepared_ndjson, file))
            if profile == profile_id && prepared_sha == sha && prepared_ndjson == ndjson =>
        {
            file
        }
        _ => read(&blobs.get_bytes(BlobOwner::Profile(profile_id), &sha)?, ndjson)?,
    };
    let key = file.bundle_id.clone().unwrap_or_else(|| DigestKey::File.of(&sha));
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

/// Whether entry `e` is only context for the others: a context type that no health log kind reads.
fn context_entry(e: &Entry) -> bool {
    is_context(e.rtype()) && ownhealth_core::health_log::kind_for_fhir(&e.resource).is_none()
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

/// A pulled resource by the version its server gives it: `<type>/<id>@<versionId>`, or `@sha-<16 hex>` of
/// its content ([`content_sha`]: the JSON without `meta.lastUpdated`, `meta.versionId` and `meta.source`)
/// when the server sends no version. One run holds each version once (`smart.rs`). The ledger does not
/// trust the version alone: a server can change a resource and keep its `versionId` ([`LedgerKey`]).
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

/// The `source_item` key of a pulled resource: [`pull_key`] with the content behind a `versionId`,
/// `<type>/<id>@<versionId>!sha-<16 hex>`. A changed resource is a new item, whatever its version says; a
/// restamped one is not. A resource of a type with no table keeps [`pull_key`]: the app shows nothing of its
/// content, so a change has nothing to correct, and a link that expires would ask again at every pull.
struct LedgerKey {
    now: String,
    /// The key that versions before issue 694 stored: no content behind the `versionId`. None when `now` is
    /// the same: the server sends no version, or the type has no table.
    before: Option<String>,
    /// [`pull_key`] and [`content_sha`] of the resource, to compare it with what an earlier pull brought.
    version: String,
    content: String,
}

impl LedgerKey {
    fn of(r: &Value, has_table: bool) -> LedgerKey {
        let (version, content) = (pull_key(r), content_sha(r));
        let versioned = has_table && !version.ends_with(&format!("@{content}"));
        LedgerKey {
            now: if versioned {
                format!("{version}!{content}")
            } else {
                version.clone()
            },
            before: versioned.then(|| version.clone()),
            version,
            content,
        }
    }

    /// The same resource with `more` behind its key: a row of it, or what the mapping read besides it.
    fn and(&self, more: &str) -> LedgerKey {
        LedgerKey {
            now: format!("{}{more}", self.now),
            before: self.before.as_ref().map(|key| format!("{key}{more}")),
            version: self.version.clone(),
            content: self.content.clone(),
        }
    }
}

/// How many bytes of earlier pulls one run reads for keys from before issue 694: as many as a run of the larger
/// connector brings. The file that passes the limit is still read, and the next run reads on from there.
const EARLIER_BYTES: usize = crate::smart::RUN_BYTES;

/// The content of each resource that the pull `document` brought, by [`pull_key`]. The first copy counts, as in
/// its import. Empty when the stored file cannot be read, and when no `room` is left for it in this run.
async fn brought_by(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    profile_id: Uuid,
    document: Uuid,
    room: &mut usize,
) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    if *room == 0 {
        return Ok(out);
    }
    let (sha, mime, filename): (String, String, Option<String>) =
        sqlx::query_as("select encode(blob_sha256, 'hex'), mime, filename from document where id = $1")
            .bind(document)
            .fetch_one(conn)
            .await?;
    let Ok(bytes) = blobs.get_bytes(BlobOwner::Profile(profile_id), &sha) else {
        return Ok(out);
    };
    *room = room.saturating_sub(bytes.len());
    if let Ok(file) = read(&bytes, is_ndjson(&mime, filename.as_deref())) {
        for e in &file.entries {
            out.entry(pull_key(&e.resource))
                .or_insert_with(|| content_sha(&e.resource));
        }
    }
    Ok(out)
}

/// The connector run a [`Run`] imports for: its source, its bundle and the unmapped resources it
/// groups.
struct Pull<'a> {
    source_id: Uuid,
    blobs: &'a BlobStore,
    /// What earlier pulls brought ([`brought_by`]), read for a key from before issue 694 only
    earlier: HashMap<Uuid, HashMap<String, String>>,
    /// How many bytes of them this run may still read ([`EARLIER_BYTES`])
    room: usize,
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
/// - Each resource is looked up in `source_item` as [`LedgerKey`] first. One this source sent before,
///   in a pull that still holds it, is skipped as a duplicate, so the next pull never brings back what
///   a person dismissed, and a new version is imported once. The ledger names this pull only for what
///   it holds: a resource that a fact or an open item of another import holds is left out, and comes
///   in on a later pull once that one is gone. An Observation is keyed row by row, so each component
///   of a panel follows that rule on its own. A medicine named only by `medicationReference` is
///   keyed with the Medication it points at, so a pull that first brings that Medication imports it
///   once. A mapped pregnancy uses a separate projection receipt so a pre-upgrade receipt
///   for the raw EpisodeOfCare does not suppress it. A key from before issue 694 names no content: the
///   stored file of the pull it names says whether the resource changed. If not, the key gets the content.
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

/// [`import_pull`] with the limit on the bytes of earlier pulls given.
pub async fn import_pull_within(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    source_id: Uuid,
    document_id: Uuid,
    earlier_bytes: usize,
) -> Result<PullSummary> {
    import_pull_tx(conn, blobs, source_id, document_id, None, earlier_bytes).await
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
    import_pull_tx(conn, blobs, source_id, document_id, identity, EARLIER_BYTES).await
}

async fn import_pull_tx(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    source_id: Uuid,
    document_id: Uuid,
    identity: Option<&str>,
    earlier_bytes: usize,
) -> Result<PullSummary> {
    use sqlx::Connection as _;
    let mut tx = conn.begin().await?;
    match import_pull_in(&mut tx, blobs, source_id, document_id, identity, earlier_bytes).await {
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
    earlier_bytes: usize,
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
    // the pull's own bytes, read before the locks: only a pull that carries a relative may add shared
    // family history, whose head every shared writer locks first; any other pull stays off it (#305
    // review round 4)
    let ndjson = mime == "application/fhir+ndjson" || filename.unwrap_or_default().to_lowercase().ends_with(".ndjson");
    let file = read(&blobs.get_bytes(BlobOwner::Profile(profile_id), &sha)?, ndjson)?;
    if carries_relatives(&file.entries) {
        family::shared::lock_history_of_profile(&mut *conn, profile_id).await?;
    }
    ownhealth_core::access::lock_profile_for_update(&mut *conn, profile_id).await?;
    let (kind, label, source_profile, issuer, granted_patient): (
        String,
        String,
        Option<Uuid>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "select kind, label, profile_id, config#>>'{endpoints,issuer}', config->>'patient' from source where id = $1",
    )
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
    let key = file.bundle_id.clone().unwrap_or_else(|| DigestKey::File.of(&sha));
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
        blobs,
        earlier: HashMap::new(),
        room: earlier_bytes,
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
        FamilyNs::Connector {
            base: fhir_base.clone(),
            patient: granted_patient,
        },
        false,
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
        FamilyNs::File,
        false,
    )
    .await?;
    Ok((summary, identity))
}

/// [`import_resources`] for a file that was imported before and is read a second time, because another file left the
/// profile. An entry comes back only if it left with that file and nothing happened to it since
/// ([`left_with_its_file`]). Nobody is asked about the others.
pub(crate) async fn import_resources_again(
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
        FamilyNs::File,
        true,
    )
    .await?;
    Ok((summary, identity))
}

/// Where the source streams of a file's relatives live (`docs/design/shared-ancestor-sources.md`,
/// section 5.5): an uploaded file's `fullUrl` base, a SMART Health Card's verified signer, or a
/// connector's authenticated server and the patient its grant names.
#[derive(Debug, Clone, Default)]
pub enum FamilyNs {
    #[default]
    File,
    Signer(String),
    Connector {
        base: Option<String>,
        patient: Option<String>,
    },
    /// A C-CDA document: each organizer's `id` as `urn:hl7ii:{root}:{extension}` in the entry's
    /// `fullUrl`, under the `recordTarget` patient id (`root|extension`).
    Ccda {
        patient: Option<String>,
    },
}

/// [`import_read`] for the relatives of one SMART Health Card: their streams live under the card's
/// verified `iss`.
pub async fn import_read_ns(
    conn: &mut PgConnection,
    file: &Read,
    profile: &Profile,
    document_id: Uuid,
    bundle_key: &str,
    label: &str,
    ns: FamilyNs,
) -> Result<(ImportSummary, String)> {
    // the card's verified signer also keys the import source of its other facts
    let signer = match &ns {
        FamilyNs::Signer(iss) => Some(iss.clone()),
        _ => None,
    };
    let (summary, identity, _) = import_with(
        conn,
        &file.entries,
        profile,
        document_id,
        bundle_key,
        None,
        label,
        file.labelled_bundles,
        signer.as_deref(),
        None,
        ns,
        false,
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
        FamilyNs::File,
        false,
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
    family_ns: FamilyNs,
    again: bool,
) -> Result<(ImportSummary, String, Tally)> {
    if let Some(e) = entries
        .iter()
        .find(|e| !e.resource.is_object() || !e.resource["resourceType"].is_string())
    {
        return Err(Error::Invalid(format!("'resourceType' missing at {}", e.pointer)));
    }
    let run_index = Index::of(entries);
    let smart_medications = pull.as_ref().filter(|p| p.kind == crate::smart::KIND).map(|p| {
        let mut index = smart_medication::Index::default();
        if let Some(base) = p.fhir_base {
            for e in entries.iter().filter(|e| e.rtype() == "Medication") {
                index.insert(base, e.full_url.as_deref(), &e.resource);
            }
        }
        index
    });

    let patients = Patients::of(entries.iter().filter(|e| e.rtype() == "Patient").collect());
    // who the file is about, resolved once ([`file_subject`]): the bundle's identity is read from it,
    // and the bundle's identity and a person's placement of the file hold only for what it names
    let subject = file_subject(entries, &patients);
    // a caller that supplies the identity (a connector's grant, Apple Health's own check) vouches
    // for the whole file
    let caller_vouched = identity.is_some();
    let identity = match identity {
        Some(i) => i.to_string(),
        None => {
            let named = match subject {
                Subject::Resolved(i) => Some(&patients[i].resource),
                Subject::Absent | Subject::Unresolved | Subject::Ambiguous => None,
            };
            mapping::match_patient(named, &profile.display_name, profile.birth_date).to_string()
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

    if carries_relatives(entries) {
        // the history head comes before the profile; the entry points lock it first, this one
        // re-takes it for callers that hold no profile lock yet (a caller that locked the profile
        // first fails the debug-build order check here)
        family::shared::lock_history_of_profile(&mut *conn, profile.id).await?;
    }
    ownhealth_core::access::lock_profile_for_update(&mut *conn, profile.id).await?;
    let family_patient = match &family_ns {
        FamilyNs::Ccda { patient } => patient.clone(),
        FamilyNs::Connector { patient, .. } => patient.clone().or_else(|| {
            entries
                .iter()
                .find(|e| e.rtype() == "Patient")
                .and_then(|e| py::get_truthy(Some(&e.resource), "id").map(|id| py::py_str(Some(id))))
        }),
        _ => patient_identifier(entries),
    };
    lock_versions(&mut *conn, profile.id).await?;
    let source = ImportSource::register(conn, document_id, bundle_key, issuer_key(entries), signer).await?;
    // a file a person moved here: the move stands in for the identity check of its relatives'
    // shared route (finding 7); a pull never is
    let placed = pull.is_none() && family::intake::placed_on(&mut *conn, document_id, profile.id).await?;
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
        family_ns,
        family_patient,
        patients,
        subject,
        caller_vouched,
        placed,
        again,
    };
    // the file's sensitivity before any entry routes: a relative read from it is compared with
    // everything the file holds, not with the entries read before it (finding 12)
    let (sensitive, unprojected) = run.scan(entries);
    let sensitive = sensitive + labelled_bundles;
    if sensitive > 0 || unprojected > 0 {
        sqlx::query(
            "update document set flags = flags
               || case when $1 > 0 then jsonb_build_object('sensitive', $1::bigint) else '{}' end
               || case when $2 > 0 then jsonb_build_object('unprojected', $2::bigint) else '{}' end
             where id = $3",
        )
        .bind(sensitive)
        .bind(unprojected)
        .bind(document_id)
        .execute(&mut *conn)
        .await?;
    }
    // episodes of care (a pregnancy) first: an observation the same file sends is judged with the
    // pregnancy it records, whatever order the file lists them in (issue 432)
    let (episodes, rest): (Vec<&Entry>, Vec<&Entry>) = entries.iter().partition(|e| e.rtype() == "EpisodeOfCare");
    for e in episodes.into_iter().chain(rest) {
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
    /// Every entry by `ResourceType/id` and by its `fullUrl`.
    fn of(entries: &'a [Entry]) -> Index<'a> {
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
        Index(index)
    }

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

/// Lock the history head of the document's household before its profile: an import may add shared
/// family history (`docs/design/shared-ancestor-sources.md`, section 5.7).
pub(crate) async fn lock_family_history_of_document(conn: &mut PgConnection, document_id: Uuid) -> Result<()> {
    let household: Option<Uuid> = sqlx::query_scalar("select household_id from document where id = $1")
        .bind(document_id)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(h) = household {
        family::shared::lock_history(conn, h).await?;
    }
    Ok(())
}

/// Whether `entries` hold a relative (a FamilyMemberHistory): only then may their import publish
/// shared family history, and only then does an entry point take the household's history head before
/// its profile ([`crate::jobs::lock_history_then_profile`]).
pub fn carries_relatives(entries: &[Entry]) -> bool {
    entries.iter().any(|e| e.rtype() == "FamilyMemberHistory")
}

fn is_ndjson(mime: &str, filename: Option<&str>) -> bool {
    mime == "application/fhir+ndjson" || filename.unwrap_or_default().to_lowercase().ends_with(".ndjson")
}

/// The bundle's Patient identifier, `system|value`, for the streams of its relatives.
fn patient_identifier(entries: &[Entry]) -> Option<String> {
    identifier_of(entries.iter().find(|e| e.rtype() == "Patient").map(|e| &e.resource)?)
}

/// A Patient's first identifier as one stream key, `system|value`, with every `\` and `|` of the
/// system escaped by a `\` (#328 review round 5): the first unescaped `|` ends the system, so
/// `("a", "b|c")` and `("a|b", "c")` are two keys, never one stream. An identifier with neither
/// character in its system keeps the plain `system|value` form.
fn identifier_of(patient: &Value) -> Option<String> {
    py::list(Some(patient), "identifier").iter().find_map(|ident| {
        let value = py::get_truthy(Some(ident), "value")?;
        let system = py::get_truthy(Some(ident), "system")
            .map(|s| py::py_str(Some(s)))
            .unwrap_or_default();
        let system = system.replace('\\', "\\\\").replace('|', "\\|");
        Some(format!("{system}|{}", py::py_str(Some(value))))
    })
}

/// An Identifier as one exact key, `(system, value)` (an empty system when it has none), or None when
/// it has no value: an identifier with no value identifies no one. The pair is kept apart, never joined
/// with a delimiter, so a `|` inside a system or a value cannot make two identifiers one.
fn identifier_key(identifier: &Value) -> Option<IdentifierKey> {
    let value = identifier
        .get("value")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())?;
    let system = identifier.get("system").and_then(Value::as_str).unwrap_or_default();
    Some((system.to_string(), value.to_string()))
}

/// An Identifier's `(system, value)` ([`identifier_key`]).
type IdentifierKey = (String, String);

/// Where an entry sits, read from its `fullUrl` (#328 review round 5): no `fullUrl`; the base of a
/// RESTful one that ends with the entry's type and id; a `urn:` or a health card's `resource:n`,
/// which names no server; or an `http(s)` URL that does not end with the entry's type and id (its
/// resource has no `id`, or another), whose server the file does not let us read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryBase {
    Unplaced,
    Rest(String),
    Urn,
    Unreadable,
}

fn entry_base(e: &Entry) -> EntryBase {
    let Some(url) = e.full_url.as_deref().filter(|u| !u.is_empty()) else {
        return EntryBase::Unplaced;
    };
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return EntryBase::Urn;
    }
    let id = py::get_truthy(Some(&e.resource), "id").map(|id| py::py_str(Some(id)));
    match id.map(|id| format!("/{}/{id}", e.rtype())) {
        Some(tail) if url.ends_with(&tail) => {
            let base = url[..url.len() - tail.len()].trim_end_matches('/');
            if base.is_empty() {
                EntryBase::Unreadable
            } else {
                EntryBase::Rest(base.to_string())
            }
        }
        _ => EntryBase::Unreadable,
    }
}

/// The base of an absolute `fullUrl` that ends with the resource's type and id ([`entry_base`]).
fn full_url_base(e: &Entry) -> Option<String> {
    match entry_base(e) {
        EntryBase::Rest(base) => Some(base),
        EntryBase::Unplaced | EntryBase::Urn | EntryBase::Unreadable => None,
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
    family_ns: FamilyNs,
    family_patient: Option<String>,
    /// Every Patient of the bundle: a relative's own subject is checked against them
    /// ([`Run::family_subject`]).
    patients: Patients<'a>,
    /// Who the file is about ([`file_subject`]), resolved once. The bundle's `identity` is read from
    /// it, and it and a person's placement of the file hold only for a relative or a record that names
    /// the same Patient, or for one that names no one in a file that names no one ([`Subject::Absent`]).
    subject: Subject,
    /// The caller supplied the identity: it holds for every record that names no other Patient of
    /// the file ([`Run::identity_of`]).
    caller_vouched: bool,
    /// A person placed the file on this profile ([`family::intake::mark_placed`]).
    placed: bool,
    /// The file was imported before ([`import_resources_again`]).
    again: bool,
}

/// Whose family history a relative is ([`Run::family_subject`]): the identity of its own subject
/// against the profile, and the patient key its stream lives under.
struct FamilySubject {
    identity: String,
    patient: Option<String>,
    /// The subject is the Patient the file is about, resolved exactly (or the file names none): a
    /// person's placement of the file vouches for it, and for no other Patient.
    bundle: bool,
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

    /// (skip, superseded candidate, sensitive labels to keep). Same JSON from the same issuer: skip. Changed at the
    /// same issuer: a conflict check naming the version it would replace, even when another issuer already holds the
    /// new JSON. Same JSON only from another issuer: skip. Another issuer's id otherwise: a separate fact.
    /// A second reading of a file brings back what left with another file, and nothing else. What comes back keeps the
    /// labels it had.
    /// What a person withdrew stays withdrawn: the same JSON is skipped, and a change of it waits, asked once. That
    /// holds for the same issuer, and when one of the two is not known. Another issuer's copy is a separate fact.
    /// `medicine` is the (name, code) a medication read from the Medication it references: the stored
    /// JSON is the request alone, so a changed Medication behind an unchanged request is a change too.
    async fn dedupe(
        &self,
        conn: &mut PgConnection,
        identity: &ResourceIdentity<'_>,
        checks: &mut Vec<Check>,
    ) -> Result<(bool, Option<Uuid>, Vec<String>)> {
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
            return Ok((true, None, Vec::new()));
        }
        if self.again {
            let matched = self.identity == "matched";
            let back = if self.reviewed_ingest {
                None
            } else {
                left_with_its_file(conn, self.profile.id, &self.source, identity, matched).await?
            };
            return Ok((back.is_none(), None, back.unwrap_or_default()));
        }
        // An assistant-supplied bundle cannot use a candidate's payload to discover a
        // previous protected resource or its identifier.
        if self.reviewed_ingest {
            return Ok((false, None, Vec::new()));
        }
        let existing = resource_versions(conn, self.profile.id, &self.source, identity, false).await?;
        // the issuer's own versions decide first: another issuer's copy never hides its update
        if existing.iter().any(|version| version.same_issuer && version.same_json) {
            return Ok((true, None, Vec::new()));
        }
        let mut withdrawn = withdrawn_versions(conn, self.profile.id, &self.source, identity, false).await?;
        withdrawn.retain(|version| !version.other_issuer);
        if withdrawn.iter().any(|version| version.same_json) {
            return Ok((true, None, Vec::new()));
        }
        // a later version of it is on file, or withdrawn itself
        withdrawn.retain(|version| !version.replaced);
        let earlier = if let Some(version) = existing.iter().find(|version| version.same_issuer) {
            version.id
        } else {
            let asked = match withdrawn.iter().find(|version| version.same_issuer) {
                Some(version) => version.id,
                None if existing.iter().any(|version| version.same_json) => return Ok((true, None, Vec::new())),
                None => match withdrawn.first() {
                    Some(version) => version.id,
                    None => return Ok((false, None, Vec::new())),
                },
            };
            if asked_after_withdrawal(conn, self.profile.id, asked, identity).await? {
                return Ok((true, None, Vec::new()));
            }
            asked
        };
        checks.push(Check {
            detail: Some("changed since import".into()),
            ..Check::fail("upstream_version", "conflict")
        });
        Ok((false, Some(earlier), Vec::new()))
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

    /// What entry `e` (mapped as `m`; None for a context entry) adds to the file's flags: whether it
    /// makes the file sensitive (a security label, or a record or relative the mapper read as
    /// sensitive), and whether a pull's bundle holds it unread (nothing read it for sensitivity). The
    /// tally of [`Run::one`] and the scan before any entry routes ([`Run::scan`]) both count with it.
    fn marks(&self, e: &Entry, m: Option<&Mapped>) -> (bool, bool) {
        let labelled = labelled(e);
        if context_entry(e) {
            return (labelled, false);
        }
        let unprojected = self.pull.is_some() && matches!(m, None | Some(Mapped::Unmapped(_) | Mapped::Skip(_)));
        (labelled || mapped_sensitive(m), unprojected)
    }

    /// The file's `sensitive` and `unprojected` counts, read from every entry before any of them is
    /// imported: the flags [`import_with`] writes at the end, written first, so a relative routed
    /// while other entries still wait is compared with the file's real sensitivity (#305 review round
    /// 2, finding 12).
    fn scan(&self, entries: &[Entry]) -> (i64, i64) {
        let mut out = (0, 0);
        for e in entries {
            let m = if context_entry(e) { None } else { self.map(e) };
            let (sensitive, unprojected) = self.marks(e, m.as_ref());
            out.0 += i64::from(sensitive);
            out.1 += i64::from(unprojected);
        }
        out
    }

    async fn one(&mut self, conn: &mut PgConnection, e: &Entry) -> Result<()> {
        let rtype = e.rtype();
        let pulled = self.pull.as_ref().map(|p| (p.source_id, p.sha.to_string()));
        // the stored file, a pull's bundle or an upload, holds every entry as received, whatever this
        // run does with it below
        if context_entry(e) {
            self.tally.context += 1;
            self.tally.sensitive += i64::from(self.marks(e, None).0);
            return Ok(()); // context for the others; kept in the stored bundle
        }
        let m = self.map(e);
        let (sensitive, unprojected) = self.marks(e, m.as_ref());
        self.tally.sensitive += i64::from(sensitive);
        let Some((source_id, sha)) = pulled else {
            self.import_one(&mut *conn, e, m, "").await?;
            return Ok(());
        };
        self.tally.unprojected += i64::from(unprojected);
        // A pull asks the source's ledger first: a resource it sent before, in this version, in a
        // pull that still holds it, is not imported again, whatever a person did with it since. One
        // this run already grouped (twice in the bundle) waits for its summary's ledger row.
        let key = self.ledger_key(e, m.as_ref());
        let m = match m {
            Some(Mapped::Observations(rows)) => return self.pull_rows(conn, e, rows, &key, source_id, &sha).await,
            other => other,
        };
        let grouped = self
            .pull
            .as_ref()
            .is_some_and(|p| p.unmapped.get(rtype).is_some_and(|g| g.keys.contains(&key.now)));
        if grouped || self.sent_before(&mut *conn, &key).await? {
            self.tally.duplicate += 1;
            self.skipped("duplicate");
            return Ok(());
        }
        match self.import_one(&mut *conn, e, m, &key.now).await? {
            Held::Here => {
                self.tally.new += 1;
                ownhealth_core::dedup::record_pulled(
                    &mut *conn,
                    source_id,
                    &key.now,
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

    /// Whether the source sent this item before, in a pull that still holds it. A key from before issue 694 does not
    /// say with which content, but the file of the pull that it names does. The key gets the content of that file,
    /// whichever it is, so it never needs the file again and the next run gets further. Other content than now: the
    /// item is new. When the file does not tell, or this run has read enough of them ([`EARLIER_BYTES`]), the key
    /// counts as it is. The file of an imported pull always tells, unless a later version reads it more strictly:
    /// then each run reads that file again.
    async fn sent_before(&mut self, conn: &mut PgConnection, key: &LedgerKey) -> Result<bool> {
        use ownhealth_core::dedup::{pulled_before, pulled_by, rename_pulled};
        use std::collections::hash_map::Entry;
        let Some(pull) = self.pull.as_mut() else {
            return Ok(false);
        };
        let (source_id, profile_id) = (pull.source_id, self.profile.id);
        if pulled_before(&mut *conn, source_id, &key.now, profile_id).await? {
            return Ok(true);
        }
        let Some(before) = &key.before else {
            return Ok(false);
        };
        let Some(document) = pulled_by(&mut *conn, source_id, before, profile_id).await? else {
            return Ok(false);
        };
        let brought = match pull.earlier.entry(document) {
            Entry::Occupied(read) => read.into_mut(),
            Entry::Vacant(unread) => {
                unread.insert(brought_by(&mut *conn, pull.blobs, profile_id, document, &mut pull.room).await?)
            }
        };
        match brought.get(&key.version) {
            Some(content) => {
                let suffix = before.strip_prefix(key.version.as_str()).unwrap_or_default();
                let named = format!("{}!{content}{suffix}", key.version);
                rename_pulled(conn, source_id, before, &named).await?;
                Ok(*content == key.content)
            }
            None => Ok(true),
        }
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
        key: &LedgerKey,
        source_id: Uuid,
        sha: &str,
    ) -> Result<()> {
        let tail = format!("{}/{}", e.rtype(), resource_id(&e.resource));
        let reference = format!("{}/{tail}", self.bundle_key);
        let mut here = false;
        for row in rows {
            let row_key = key.and(&row.suffix);
            if self.sent_before(&mut *conn, &row_key).await? {
                self.skipped("duplicate");
                continue;
            }
            let (t, rf) = (format!("{tail}{}", row.suffix), format!("{reference}{}", row.suffix));
            if self.observation(&mut *conn, e, &row, &t, &rf).await? {
                here = true;
                ownhealth_core::dedup::record_pulled(
                    &mut *conn,
                    source_id,
                    &row_key.now,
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

    /// [`LedgerKey`], plus what the mapping read besides the resource. A medication named only by
    /// `medicationReference` maps from the Medication it points at, so its key carries that
    /// Medication's [`content_sha`], or `+unresolved` when the bundle does not hold it: a later pull
    /// that brings the Medication imports the request once, and an unchanged one stays a duplicate.
    fn ledger_key(&self, e: &Entry, mapped: Option<&Mapped>) -> LedgerKey {
        let r = &e.resource;
        let key = LedgerKey::of(r, mapped.is_some());
        // Older importers kept EpisodeOfCare under the raw key without projecting it. Give
        // each mapped episode version its own receipt, written only after insertion or review
        // routing. A sibling in the same bundle cannot satisfy it, and a dismissal still sticks.
        if matches!(mapped, Some(Mapped::Log { spec, .. }) if spec.kind == "pregnancy_episode") {
            return key.and("#projection");
        }
        if !by_reference(r) {
            return key;
        }
        let reference = r["medicationReference"].get("reference").and_then(Value::as_str);
        match self.resolve_medication(e, reference) {
            Some(medication) => key.and(&format!("+{}", content_sha(medication))),
            None => key.and("+unresolved"),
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
        let medication = e.resource["medicationReference"]["reference"].as_str();
        map_with(e, self.profile.id, |reference| {
            if reference == medication {
                self.resolve_medication(e, reference)
            } else {
                self.index.resolve(reference)
            }
        })
    }

    /// Import one resource as `m` maps it. `key` is its ledger key in a pull (empty for a file).
    /// Says whether this import holds it now, for the ledger.
    async fn import_one(&mut self, conn: &mut PgConnection, e: &Entry, m: Option<Mapped>, key: &str) -> Result<Held> {
        let rid = resource_id(&e.resource);
        let tail = format!("{}/{rid}", e.rtype());
        let reference = format!("{}/{tail}", self.bundle_key);
        let held = |here: bool| if here { Held::Here } else { Held::Elsewhere };
        // a second reading asks nothing: the first one did
        if matches!(m, None | Some(Mapped::Unmapped(_)))
            && (self.again
                || self
                    .source
                    .pending(conn, self.profile.id, &tail, &e.resource, self.reviewed_ingest)
                    .await?)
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
        let (skip, previous, labels) = self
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
        let source = normalize::ValueSource::new(true, Some(resource), Some(reference), row.loinc.as_deref());
        // stored, and routed to review or not, as if no pregnancy were recorded (issues 432 and 517)
        let (mut obs, norm_checks) =
            normalize_observation(conn, self.profile, self.document_id, source, row, resource, None, false).await?;
        obs.report_key = self.report_keys.get(base_tail).cloned();
        keep_labels(&mut obs, labels);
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
        let identity = self.identity_of(e);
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
                ..RouteFact::new(&obs, timing.precision(), &src, &checks, 1.0, allowance, &identity)
            },
        )
        .await?;
        self.summary.count(&result);
        Ok(true)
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
        let (skip, previous, labels) = self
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
        let mut record = record.clone();
        record.common_mut().sensitivity = labels_added(labels, &record.common().sensitivity);
        // A future Encounter marked as finished needs review before it can be saved.
        if let RecordIn::Visit(visit) = &record
            && visit.needs_planned_status()
        {
            checks.push(Check::fail("period_start", "date_invalid"));
        }
        let allowance = if checks.iter().all(|c| c.ok) {
            "structured_valid"
        } else {
            "structured_partial"
        };
        let allowance = ownhealth_core::documents::extraction_allowance(self.reviewed_ingest, allowance);
        let identity = self.identity_of(e);
        let decision = auto_accept(1.0, &checks, allowance, &identity, DEFAULT_THRESHOLD);
        let src = self.src(reference, record.common().effective_at);
        if decision.auto {
            add_record(conn, &record, &SrcRef::New(src), RecordOptions::new("import")).await?;
            self.summary.accepted += 1;
            return Ok(true);
        }
        let mut payload = json!({
            "projection": "record",
            "record_kind": record.kind(),
            "record": record_json(&record)?,
            "src": serde_json::to_value(&src)?,
            "supersedes": previous.map(|p| p.to_string()),
            "checks": serde_json::to_value(&checks)?,
            "identity": identity,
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

/// Who a file, a relative or a record names as its patient, among the file's Patients (#328 review
/// round 5). [`file_subject`] computes it once for the file and [`resolve_patient`] for each resource
/// that names its own; every reader matches on all four cases, so an unresolved subject can never
/// pass for an absent one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subject {
    /// Nothing names a patient, and the file holds no Patient: the file's own person.
    Absent,
    /// A patient is named, and no Patient of the file is it: a reference, an identifier or a
    /// `fullUrl` that matches none, a display alone, a contained or another type's reference.
    Unresolved,
    /// Exactly this Patient: an index in [`Patients`].
    Resolved(usize),
    /// More than one Patient could be it: a key several Patients share, no subject in a file with
    /// several Patients, or a file whose Compositions disagree.
    Ambiguous,
}

/// The bundle's Patients, indexed once per bundle (#305 review round 5): by `fullUrl` and by id, each
/// key with every Patient that has it, so a key two Patients share stays ambiguous.
pub(crate) struct Patients<'a> {
    entries: Vec<&'a Entry>,
    by_url: HashMap<&'a str, Vec<usize>>,
    by_id: HashMap<String, Vec<usize>>,
    /// By `fullUrl` and id together: the Patient a base-qualified relative reference names.
    by_url_id: HashMap<(String, String), Vec<usize>>,
    /// By each identifier a Patient carries, `(system, value)` ([`identifier_key`]).
    by_identifier: HashMap<IdentifierKey, Vec<usize>>,
}

impl<'a> Patients<'a> {
    pub(crate) fn of(entries: Vec<&'a Entry>) -> Self {
        let mut by_url: HashMap<&'a str, Vec<usize>> = HashMap::new();
        let mut by_id: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_url_id: HashMap<(String, String), Vec<usize>> = HashMap::new();
        let mut by_identifier: HashMap<IdentifierKey, Vec<usize>> = HashMap::new();
        for (i, p) in entries.iter().enumerate() {
            let mut keys: Vec<IdentifierKey> = py::list(Some(&p.resource), "identifier")
                .iter()
                .filter_map(identifier_key)
                .collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                by_identifier.entry(key).or_default().push(i);
            }
            let url = p.full_url.as_deref();
            if let Some(url) = url {
                by_url.entry(url).or_default().push(i);
            }
            if let Some(id) = py::get_truthy(Some(&p.resource), "id") {
                let id = py::py_str(Some(id));
                if let Some(url) = url {
                    by_url_id.entry((url.to_string(), id.clone())).or_default().push(i);
                }
                by_id.entry(id).or_default().push(i);
            }
        }
        Patients {
            entries,
            by_url,
            by_id,
            by_url_id,
            by_identifier,
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn url(&self, url: &str) -> &[usize] {
        self.by_url.get(url).map_or(&[], Vec::as_slice)
    }

    fn id(&self, id: &str) -> &[usize] {
        self.by_id.get(id).map_or(&[], Vec::as_slice)
    }

    /// The Patients that carry this identifier key.
    fn identified(&self, key: &IdentifierKey) -> &[usize] {
        self.by_identifier.get(key).map_or(&[], Vec::as_slice)
    }

    /// The Patients with this id at this `fullUrl`.
    fn at(&self, url: &str, id: &str) -> &[usize] {
        self.by_url_id
            .get(&(url.to_string(), id.to_string()))
            .map_or(&[], Vec::as_slice)
    }
}

impl std::ops::Index<usize> for Patients<'_> {
    type Output = Entry;
    fn index(&self, i: usize) -> &Entry {
        self.entries[i]
    }
}

/// A reference and the version it names: `<head>/_history/<version>` with a version that is one
/// non-empty path segment gives `<head>` and that version; a reference with no `/_history/` is
/// itself, with no version. None for a malformed version (empty, or with more segments after it),
/// which names nothing.
fn versioned(reference: &str) -> Option<(&str, Option<&str>)> {
    match reference.split_once("/_history/") {
        None => Some((reference, None)),
        Some((head, version)) if !version.is_empty() && !version.contains('/') => Some((head, Some(version))),
        Some(_) => None,
    }
}

/// Who the file is about, resolved once for both the bundle's identity and what it vouches for
/// (#328 review rounds 4 and 5). Each Composition's `subject` is resolved exactly
/// ([`resolve_patient`], read against the Composition's own base); a Composition with no subject, or
/// a file with none, is about the file's only Patient, about no one when it holds several
/// ([`Subject::Ambiguous`]), and [`Subject::Absent`] when it holds none. Several Compositions must
/// all name the same: any disagreement, including one with no subject beside one that names a
/// Patient the file does not hold, is [`Subject::Ambiguous`]. Nothing falls back to the first
/// Composition or the first Patient, and nothing matches by suffix.
fn file_subject(entries: &[Entry], patients: &Patients<'_>) -> Subject {
    let mut named = entries
        .iter()
        .filter(|e| e.rtype() == "Composition")
        .map(|c| resolve_patient(c, "subject", patients));
    let Some(first) = named.next() else {
        return unnamed(patients);
    };
    if named.all(|s| s == first) {
        first
    } else {
        Subject::Ambiguous
    }
}

/// Who a resource that names no patient is about: the file's only Patient, no one when it holds
/// several, and the file's own person when it holds none.
fn unnamed(patients: &Patients<'_>) -> Subject {
    match patients.len() {
        0 => Subject::Absent,
        1 => Subject::Resolved(0),
        _ => Subject::Ambiguous,
    }
}

/// Whether a Reference value names someone: a non-empty `reference`, an `identifier`, or a
/// non-empty `display`. An absent, null or empty one names no one.
fn names_someone(subject: Option<&Value>) -> bool {
    let Some(subject) = subject.filter(|s| !s.is_null()) else {
        return false;
    };
    let text = |key: &str| {
        subject
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|t| !t.trim().is_empty())
    };
    text("reference") || text("display") || subject.get("identifier").is_some_and(|i| !i.is_null())
}

/// The Patient that `referrer`'s `field` (a relative's `patient`, a Composition's or a record's
/// `subject`) names, by exact match only (#305 review rounds 4 to 6, #328 review rounds 4 and 5),
/// total over every reference shape. The referrer's own base is read here ([`entry_base`]), so no
/// caller can resolve a reference without it.
///
/// - A reference that is a Patient's `fullUrl` names that Patient; an absolute, `urn:` or
///   `resource:n` reference names nothing else.
/// - A relative `Patient/id` resolves against the referrer's base, as FHIR resolves a relative
///   reference inside a bundle. From a RESTful `fullUrl` it names the Patient at `{base}/Patient/id`
///   with that id, never one at another base, even when one Patient alone has that id; a Patient with
///   no `fullUrl` stands for it only when it is the one Patient with that id. From a referrer with no
///   `fullUrl` it names the one Patient with that id. From a `urn:` `fullUrl`, which names no server,
///   it names the one Patient with that id that sits at no server either (no `fullUrl`, or a `urn:`).
///   From a RESTful `fullUrl` that does not end with the referrer's type and id, whose server we
///   cannot read, it names only a Patient with no `fullUrl` (#328 review round 5).
/// - A version is read only as `/_history/<one non-empty segment>`; any other `/_history/` names
///   nothing. A version names only the Patients whose `meta.versionId` is that version, as FHIR
///   resolves a version-specific reference, so two versions of one Patient are one Patient to such
///   a reference and a version the file does not hold names no one (#328 review round 15); a
///   reference with no version keeps every version, which is ambiguous when there are several. Nothing ever matches by suffix, so `https://two.example/fhir/Patient/p` never
///   names `https://one.example/fhir/Patient/p`, and a Patient the file left out is never named.
/// - An `identifier` with no reference names the one Patient that carries it.
/// - A `display` alone names someone the file cannot tell apart: [`Subject::Unresolved`].
/// - Only a value that names no one is about the file's only Patient ([`unnamed`]).
fn resolve_patient(referrer: &Entry, field: &str, patients: &Patients<'_>) -> Subject {
    let subject = referrer.resource.get(field).filter(|s| !s.is_null());
    let reference = subject
        .and_then(|p| p.get("reference"))
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty());
    let Some((r, version)) = reference.map_or(Some(("", None)), versioned) else {
        return Subject::Unresolved;
    };
    // the Patients a version-specific reference may name: that version only; every candidate list
    // below goes through it
    let of_version = |hits: &[usize]| -> Vec<usize> {
        hits.iter()
            .copied()
            .filter(|i| {
                version
                    .is_none_or(|v| patients[*i].resource.pointer("/meta/versionId").and_then(Value::as_str) == Some(v))
            })
            .collect()
    };
    let one = |hits: &[usize]| match of_version(hits).as_slice() {
        [] => Subject::Unresolved,
        [i] => Subject::Resolved(*i),
        _ => Subject::Ambiguous,
    };
    if !names_someone(subject) {
        return unnamed(patients);
    }
    if reference.is_none() {
        // an identifier is an identity: it names the Patient that carries it, never "the only one"
        if let Some(identifier) = subject.and_then(|p| p.get("identifier")).filter(|i| !i.is_null()) {
            return identifier_key(identifier).map_or(Subject::Unresolved, |key| one(patients.identified(&key)));
        }
        // a display alone (#328 review round 5, Gemini 7)
        return Subject::Unresolved;
    }
    let by_url = patients.url(r);
    // an absolute, `urn:` or SMART Health Card `resource:n` reference names a `fullUrl` and nothing else
    if !by_url.is_empty() || r.contains(':') {
        return one(by_url);
    }
    let Some(id) = r
        .strip_prefix("Patient/")
        .filter(|id| !id.is_empty() && !id.contains('/'))
    else {
        return Subject::Unresolved;
    };
    let same_id = of_version(patients.id(id));
    let same_id = same_id.as_slice();
    let base_of = |i: &usize| entry_base(&patients[*i]);
    // the one Patient with the id among those `fits` admits; several when any of them could be it
    let only = |fits: &dyn Fn(&EntryBase) -> bool| match same_id {
        [i] if fits(&base_of(i)) => Subject::Resolved(*i),
        ids if ids.len() > 1 && ids.iter().any(|i| fits(&base_of(i))) => Subject::Ambiguous,
        _ => Subject::Unresolved,
    };
    match entry_base(referrer) {
        // the reference against the referrer's own base: the Patient at that `fullUrl`, never one at
        // another base, even when it is the only one with the id; a Patient with no `fullUrl` sits at
        // no base, so it stands only when no other Patient has the id (#305 review round 6)
        EntryBase::Rest(base) => match patients.at(&format!("{base}/{r}"), id) {
            [] => only(&|b| *b == EntryBase::Unplaced),
            hits => one(hits),
        },
        // no `fullUrl`: the one Patient with the id
        EntryBase::Unplaced => one(same_id),
        // a `urn:` names no server: never a Patient at one (#328 review round 5, Gemini 2)
        EntryBase::Urn => only(&|b| matches!(b, EntryBase::Unplaced | EntryBase::Urn)),
        // a server whose base the file does not let us read: only a Patient that sits nowhere
        EntryBase::Unreadable => only(&|b| *b == EntryBase::Unplaced),
    }
}

impl Run<'_> {
    /// The identity a record or a reading of `e` is accepted under (#328 review round 5): the
    /// file's, for one that names no patient or names the Patient the file is about. One that names
    /// another Patient of the file is matched against the profile on its own, as a relative of that
    /// Patient is ([`Run::family_subject`]), so the file's match never carries another person's
    /// record. One whose patient the file cannot resolve, or resolves ambiguously, is held
    /// (`missing`), unless the caller supplied the identity: a connector's grant or Apple Health's
    /// check vouches for the file's records, whose Patient a pull need not carry.
    fn identity_of(&self, e: &Entry) -> String {
        let field = ["subject", "patient"]
            .into_iter()
            .find(|f| names_someone(e.resource.get(*f)));
        let Some(field) = field else {
            return self.identity.to_string();
        };
        match resolve_patient(e, field, &self.patients) {
            Subject::Resolved(i) if self.subject == Subject::Resolved(i) => self.identity.to_string(),
            Subject::Resolved(i) => mapping::match_patient(
                Some(&self.patients[i].resource),
                &self.profile.display_name,
                self.profile.birth_date,
            )
            .to_string(),
            Subject::Absent => self.identity.to_string(),
            Subject::Unresolved | Subject::Ambiguous if self.caller_vouched => self.identity.to_string(),
            Subject::Unresolved | Subject::Ambiguous => "missing".to_string(),
        }
    }

    /// Whose family history the relative `e` is, from its own `patient` (#305 review round 2,
    /// finding 1), resolved by [`resolve_patient`]. The bundle's identity holds only for a relative of
    /// the Patient the file is about (#305 review round 6), and for a relative that names no one in a
    /// file that holds no Patient and names no one either ([`Subject::Absent`], #328 review round 5:
    /// a file whose summary names a Patient it does not hold is not about its own person). A relative
    /// of another Patient in the bundle is checked against the profile on its own, and its stream
    /// lives under that Patient's identifier. A relative whose Patient is unresolved or ambiguous, or
    /// that names no one in a file that names someone it cannot resolve, is held (`missing`), whether
    /// the file was uploaded or a person moved it here; a pull's is a `mismatch`.
    fn family_subject(&self, e: &Entry) -> FamilySubject {
        let held = |identity: &str| FamilySubject {
            identity: identity.into(),
            patient: None,
            bundle: false,
        };
        let granted = match &self.family_ns {
            FamilyNs::Connector { patient: Some(g), .. } => Some(g.as_str()),
            _ => None,
        };
        let unresolved = if granted.is_some() { "mismatch" } else { "missing" };
        let (index, subject) = match resolve_patient(e, "patient", &self.patients) {
            Subject::Resolved(i) => (i, &self.patients[i].resource),
            Subject::Absent => match self.subject {
                // a file with no Patient that names no one, and a relative that names no one: the
                // file's own person
                Subject::Absent => {
                    return FamilySubject {
                        identity: self.identity.into(),
                        patient: self.family_patient.clone(),
                        bundle: true,
                    };
                }
                Subject::Unresolved | Subject::Ambiguous | Subject::Resolved(_) => return held(unresolved),
            },
            Subject::Unresolved | Subject::Ambiguous => return held(unresolved),
        };
        let bundle = self.subject == Subject::Resolved(index);
        let identity = if bundle {
            self.identity.to_string()
        } else {
            mapping::match_patient(Some(subject), &self.profile.display_name, self.profile.birth_date).to_string()
        };
        let subject_id = py::get_truthy(Some(subject), "id").map(|id| py::py_str(Some(id)));
        let patient = match &self.family_ns {
            FamilyNs::File | FamilyNs::Signer(_) => identifier_of(subject),
            FamilyNs::Connector { patient: Some(g), .. } => {
                if subject_id.as_deref() != Some(g.as_str()) {
                    return held("mismatch");
                }
                Some(g.clone())
            }
            FamilyNs::Connector { patient: None, .. } => subject_id,
            FamilyNs::Ccda { .. } => self.family_patient.clone(),
        };
        FamilySubject {
            identity,
            patient,
            bundle,
        }
    }

    /// The source stream of a relative (section 5.5) under its subject's patient key, or None when a
    /// part is missing.
    fn family_stream(&self, e: &Entry, patient: Option<&str>) -> Option<family::intake::Stream> {
        use family::resolve::NsKind;
        if let FamilyNs::Ccda { .. } = &self.family_ns {
            let (root, extension) = e
                .full_url
                .as_deref()
                .and_then(|u| u.strip_prefix("urn:hl7ii:"))
                .and_then(|u| u.split_once(':'))?;
            return family::intake::Stream::new(NsKind::CcdaRoot, Some(root), patient, Some(extension));
        }
        let id = py::get_truthy(Some(&e.resource), "id").map(|id| py::py_str(Some(id)))?;
        let resource = format!("{}/{id}", e.rtype());
        match &self.family_ns {
            FamilyNs::File => {
                family::intake::Stream::new(NsKind::FhirBase, full_url_base(e).as_deref(), patient, Some(&resource))
            }
            FamilyNs::Signer(iss) => {
                family::intake::Stream::new(NsKind::ShcSigner, Some(iss), patient, Some(&resource))
            }
            FamilyNs::Connector { base, .. } => {
                family::intake::Stream::new(NsKind::Connector, base.as_deref(), patient, Some(&resource))
            }
            FamilyNs::Ccda { .. } => None,
        }
    }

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
        let (skip, previous, _) = self.dedupe(conn, &identity, &mut checks).await?;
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
        let identity = self.identity_of(e);
        let decision = auto_accept(1.0, &checks, allowance, &identity, DEFAULT_THRESHOLD);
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
                    "identity": identity,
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
        Version::New(kept) => {
            labels.extend(kept.labels);
            log::add(conn, spec, profile_id, &fields, &labels, &src, &opts).await?
        }
        Version::Changed(id) | Version::Hidden(id) => {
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
        // the mapper's own checks, before the version check adds its own: a failed one holds the
        // relative on the shared route too (#328 review round 15)
        let mapped = checks.clone();
        let (skip, previous, labels) = self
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
        // the first reading of the file filed this relative already, also for a shared ancestor
        if self.again && skip {
            self.skipped("duplicate");
            return Ok(false);
        }
        // the relative's own subject decides its identity and its stream, never the bundle's alone
        let subject = self.family_subject(e);
        // every relative read from a file is frozen as an observation, on the local path too
        let obs = family::intake::store(
            &mut *conn,
            &family::intake::Receipt {
                household: self.profile.household_id,
                document: self.document_id,
                locator: format!("{}{}", self.bundle_key, e.pointer),
                stream: self.family_stream(e, subject.patient.as_deref()),
                resource: &e.resource,
                member,
                file_patient: subject.bundle,
            },
        )
        .await?;
        let src = self.src(reference, None);
        // An assistant-supplied bundle holds every relative for review on the local path, as in v1.0.4. One that comes
        // back with labels was on this profile alone, and stays there: the shared path reads the resource, not them.
        let routed = if self.reviewed_ingest || !labels.is_empty() {
            family::intake::Routed::Local { adopt: None }
        } else {
            family::intake::route(
                &mut *conn,
                &obs,
                self.profile.id,
                member,
                &src,
                skip || previous.is_some(),
                subject.identity == "matched" || obs.placement_vouches(self.placed),
                &mapped,
            )
            .await?
        };
        let mut member = member.clone();
        member.sensitivity = labels_added(labels, &member.sensitivity);
        let adopt = match routed {
            family::intake::Routed::Local { adopt } => adopt,
            family::intake::Routed::Published { .. } => {
                self.summary.accepted += 1;
                return Ok(true);
            }
            family::intake::Routed::Queued(_) => {
                self.summary.queued += 1;
                self.count(&["shared_relative".to_string()]);
                return Ok(true);
            }
            family::intake::Routed::Replay => {
                self.skipped("duplicate");
                return Ok(false);
            }
        };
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
        let decision = auto_accept(1.0, &checks, allowance, &subject.identity, DEFAULT_THRESHOLD);
        if decision.auto {
            let added = family::add(&mut *conn, &member, &SrcRef::New(src), "import", None, None).await?;
            if let Some(ancestor) = adopt {
                family::intake::suggest_adopt(conn, &obs, self.profile.id, added.id, ancestor).await?;
            }
            self.summary.accepted += 1;
            return Ok(true);
        }
        let mut payload = json!({
            "projection": "family_member",
            "member": serde_json::to_value(&member)?,
            "src": serde_json::to_value(&src)?,
            "supersedes": previous.map(|p| p.to_string()),
            "checks": serde_json::to_value(&checks)?,
            "identity": subject.identity,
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
/// The mapper's reading of entry `e` for profile `pid`; None for a type with no table. `resolve`
/// finds a medication's referenced Medication.
fn map_with<'a>(e: &'a Entry, pid: Uuid, resolve: impl Fn(Option<&str>) -> Option<&'a Value>) -> Option<Mapped> {
    let r = &e.resource;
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
        "MedicationStatement" | "MedicationRequest" => Some(mapping::medication(r, pid, resolve)),
        "FamilyMemberHistory" => Some(mapping::family_member_history(r, pid)),
        "MedicationAdministration" if by_reference(r) => {
            mapping::health_log(r, resolve(r["medicationReference"]["reference"].as_str()))
        }
        _ => mapping::health_log(r, None),
    }
}

/// Whether entry `e` carries a sensitivity label of its own: a category label, or the generic
/// restriction OwnHealth's export writes for a relative that is sensitive through its files
/// ([`mapping::is_sensitive`]).
fn labelled(e: &Entry) -> bool {
    mapping::is_sensitive(&e.resource)
}

/// How many entries of `file`, read as an upload for `profile`, are sensitive, its labelled Bundles
/// included: the `sensitive` count an import of it writes ([`Run::scan`]). A SMART Health Card
/// document scans every card with it before any card's relative routes (#305 review round 4).
pub fn file_sensitive(file: &Read, profile: Uuid) -> i64 {
    let index = Index::of(&file.entries);
    let sensitive = file
        .entries
        .iter()
        .filter(|e| {
            labelled(e)
                || (!context_entry(e)
                    && mapped_sensitive(map_with(e, profile, |reference| index.resolve(reference)).as_ref()))
        })
        .count();
    i64::try_from(sensitive).unwrap_or(i64::MAX) + file.labelled_bundles
}

fn mapped_sensitive(m: Option<&Mapped>) -> bool {
    match m {
        // gate: labels, a clinical record has no restriction; a relative's is in `is_sensitive`
        Some(Mapped::Record { record, .. }) => !record.common().sensitivity.is_empty(),
        Some(Mapped::Family { member, .. }) => member.is_sensitive(),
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

/// The refusal of a held future visit accepted as a visit that took place: review must change its
/// date or make it planned.
pub const HELD_FUTURE_VISIT: &str = "visit_future_day";

/// The refusal of a held visit whose Encounter status was unknown, unlisted, or missing: review
/// must choose a visit status before accepting it.
pub const HELD_UNKNOWN_VISIT_STATUS: &str = "visit_status_unknown";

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
        return Ok(Version::New(Kept::default()));
    };
    let Some(resource_type) = resource["resourceType"].as_str() else {
        return Ok(Version::New(Kept::default()));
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
/// and must get its own review decision. A withdrawn visit is a target too: the update comes after it.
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
    let (target, sensitive, source, withdrawn) = loop {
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
             where l.status in ('current', 'provisional', 'retracted') for update of e",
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
            "current" | "provisional" => break (*target, *sensitive, *source, false),
            "retracted" => break (*target, *sensitive, *source, true),
            _ => return Err(conflict()),
        }
    };
    if !permission.has("read:records") || sensitive && !permission.may_read_sensitive("read:records") {
        return Err(conflict());
    }
    if let Some(source) = source
        && !ownhealth_core::documents::earlier_file_allows(conn, &permission, source, withdrawn).await?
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
    if let RecordIn::Visit(visit) = &record {
        let held_status = payload.get("checks").and_then(Value::as_array).is_some_and(|checks| {
            checks.iter().any(|c| {
                c.get("name").and_then(Value::as_str) == Some("visit_status")
                    && c.get("ok").and_then(Value::as_bool) == Some(false)
            })
        });
        if held_status && visit.visit_status.is_none() {
            return Err(Error::coded(
                HELD_UNKNOWN_VISIT_STATUS,
                "This Encounter did not say whether the visit took place. Accept it with a visit status.",
                json!({"field": "visit_status"}),
                false,
            ));
        }
        if visit.needs_planned_status() {
            return Err(Error::coded(
                HELD_FUTURE_VISIT,
                "A visit that took place cannot start on a future day. Accept it with its real date, or as planned.",
                json!({"field": "period_start"}),
                false,
            ));
        }
    }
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
    // The writer lock comes before the stored version, as a correction by hand takes them: the other way round
    // the two wait for each other until the server aborts one.
    ownhealth_core::lock_set::lock_record_writers(conn, record.common().profile_id, &[record.table()]).await?;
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
        Version::Changed(old) | Version::Hidden(old) => {
            supersede_record_from_source(conn, old, &record, &src, "person", "updated at the source").await?
        }
        Version::New(kept) => {
            record.common_mut().sensitivity = labels_added(kept.labels, &record.common().sensitivity);
            add_record(conn, &record, &src, RecordOptions::new("person")).await?
        }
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
    let mut member = if recorded_death_age.is_some() {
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
        Version::Changed(old) | Version::Hidden(old) => {
            family::supersede_from_source(conn, old, &member, &src, "person", "updated at the source").await?
        }
        Version::New(kept) => {
            member.sensitivity = labels_added(kept.labels, &member.sensitivity);
            member.restricted |= kept.restricted;
            family::add(conn, &member, &src, "person", None, None).await?
        }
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

/// Received codes win; normalization fills the derived layer for both import and recheck.
/// `reproductive_facts` false judges as if no pregnancy were recorded, as every stored row is
/// (issue 517). With `true` only the checks are used, for a recheck a reviewer is shown.
#[allow(clippy::too_many_arguments)]
async fn normalize_observation(
    conn: &mut PgConnection,
    profile: &Profile,
    document_id: Uuid,
    source: normalize::ValueSource<'_>,
    row: &mapping::ObsRow,
    resource: &Value,
    permission: Option<&Permission>,
    reproductive_facts: bool,
) -> Result<(ObservationIn, Vec<Check>)> {
    // judged and stored with the timing the source sent: a dateTime keeps its offset, so its
    // local date is the date the row is judged and shown on
    let timing = row
        .timing
        .unwrap_or_else(|| EffectiveTiming::unspecified(Utc::now().fixed_offset()));
    let when = timing.at();
    let nonempty = |v: &Option<String>| {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let received_loinc = nonempty(&row.loinc);
    let received_ucum = nonempty(&normalize::explicit_ucum(source, normalize::ReviewedUnit::Stored));
    let loinc_ok = mapping::loinc_valid(row.loinc.as_deref());
    // the resource's language, by the rule rederive reads it with
    let lang = normalize::resource_language(resource);
    let printed_unit = received_ucum.as_deref().or(row.printed_unit.as_deref());
    // judged on the value and bounds it stores: the received ones, of the range that applies
    let ctx = normalize::JudgingContext::for_review(
        &mut *conn,
        profile.id,
        timing,
        profile.sex_at_birth.as_deref(),
        profile.birth_date,
        permission,
    )
    .await?
    .with_reproductive_facts(reproductive_facts);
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
        pregnancy_range_sent: normalize::sent_pregnancy_range(&row.ref_ranges),
        scale_conflict: sent.scale_conflict,
        unitless_bounds: sent.unitless_bounds,
        inactive: sent.inactive,
    };
    let provider = normalize::report_provider(&mut *conn, Some(document_id)).await?;
    let normalized = normalize::normalize_received_row_with_facts(
        &mut *conn,
        &normalize::RowIn {
            profile_id: profile.id,
            printed_name: &row.printed_name,
            printed_value: &row.printed_value,
            printed_unit,
            printed_range: sent.text.as_deref(),
            printed_flag: row.interpretation.as_deref(),
            timing,
            lang,
            specimen: None,
            // the report's lab, so an unmapped name gets the group every other path gives it
            provider: provider.as_deref(),
            // the received LOINC and UCUM code are truth like the printed text: they drive the
            // derived layer (alias group, canonical value), not only the columns they land in
            loinc: received_loinc.as_deref(),
            method: None,
            document_id: Some(document_id),
        },
        &received,
        permission,
        reproductive_facts,
    )
    .await;
    let normalized = normalized?;
    let (mut obs, mut checks) = (normalized.observation, normalized.checks);
    let pregnancy = normalize::sent_pregnancy_effect(&row.ref_ranges, &sent, &ctx);
    // the fields the importer owns, then the received codes
    obs.profile_id = profile.id;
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
    obs.document_id = Some(document_id);
    obs.sensitivity = mapping::sensitivity(resource);
    // issue 432, as the printed path does: judged on a general range the source sent beside one
    // for pregnancy with no pregnancy recorded, the assumption the resolver stored is said; a range
    // that cannot judge the value assumes nothing; a recorded pregnancy leaves it unjudged
    let assumed = obs.ref_basis.as_ref().is_some_and(|b| b.assumed_not_pregnant);
    match pregnancy {
        normalize::PregnancyEffect::Assumed if assumed => {
            checks.retain(|c| !(c.name == "range" && c.ok));
            checks.push(normalize::assumed_not_pregnant_check());
        }
        normalize::PregnancyEffect::Unjudged => {
            checks.retain(|c| c.name != "range");
            checks.push(normalize::pregnancy_unjudged_check());
        }
        normalize::PregnancyEffect::Assumed | normalize::PregnancyEffect::None => {}
    }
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

    /// One table over every shape of a relative's `patient.reference` (#305 review round 4,
    /// findings 5 and 8): only an exact match names a Patient, and a Patient the file left out is
    /// never named, not even in a file that holds no Patient.
    #[test]
    fn a_relative_names_its_patient_only_by_exact_reference() {
        let entry = |url: Option<&str>, resource: Value| Entry {
            pointer: "/".into(),
            resource,
            full_url: url.map(str::to_string),
        };
        let patient = |url: Option<&str>, id: &str| entry(url, json!({"resourceType": "Patient", "id": id}));
        let relative = |url: Option<&str>, reference: Option<&str>| {
            let mut r = json!({"resourceType": "FamilyMemberHistory", "id": "r"});
            if let Some(reference) = reference {
                r["patient"] = json!({"reference": reference});
            }
            entry(url, r)
        };
        let one = "https://one.example/fhir";
        let two = "https://two.example/fhir";
        let p1 = patient(Some(&format!("{one}/Patient/p")), "p");
        let p2 = patient(Some(&format!("{two}/Patient/p")), "p");
        let q = patient(Some("urn:uuid:7d1c0a52-1f0e-4c1a-9a8e-2b8c1f0e4c1a"), "q");
        let bare = patient(None, "b");
        let card = patient(Some("resource:0"), "c");
        let p3 = patient(Some("https://three.example/fhir/Patient/p"), "p");
        let unplaced = patient(None, "p");
        let misfiled = patient(Some(&format!("{one}/Patient/p")), "q");
        let rel_one = format!("{one}/FamilyMemberHistory/r");
        let rel_two = format!("{two}/FamilyMemberHistory/r");
        // a Patient at version `v` (#328 review round 15: a version names only that version)
        let at_version = |e: &Entry, v: &str| {
            let mut e = e.clone();
            e.resource["meta"] = json!({"versionId": v});
            e
        };
        let bare3 = at_version(&bare, "3");
        let p1v1 = at_version(&p1, "1");
        let p1v2 = at_version(&p1, "2");
        let p2v2 = at_version(&p2, "2");
        // what the case shows, the relative's fullUrl, its reference, the file's Patients, the answer
        type Case<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Vec<&'a Entry>, Subject);
        let cases: Vec<Case<'_>> = vec![
            ("relative", None, Some("Patient/b"), vec![&bare], Subject::Resolved(0)),
            (
                "relative, versioned",
                None,
                Some("Patient/b/_history/3"),
                vec![&bare3],
                Subject::Resolved(0),
            ),
            (
                "relative, a version the file does not hold",
                None,
                Some("Patient/b/_history/2"),
                vec![&bare3],
                Subject::Unresolved,
            ),
            (
                "relative, versioned, a Patient with no version",
                None,
                Some("Patient/b/_history/3"),
                vec![&bare],
                Subject::Unresolved,
            ),
            (
                "relative, other id",
                None,
                Some("Patient/c"),
                vec![&bare],
                Subject::Unresolved,
            ),
            (
                "absolute",
                None,
                Some("https://one.example/fhir/Patient/p"),
                vec![&p1, &q],
                Subject::Resolved(0),
            ),
            (
                "absolute, another server",
                None,
                Some("https://two.example/fhir/Patient/p"),
                vec![&p1],
                Subject::Unresolved,
            ),
            (
                "absolute, versioned",
                None,
                Some("https://one.example/fhir/Patient/p/_history/1"),
                vec![&p1v1],
                Subject::Resolved(0),
            ),
            (
                "absolute, two versions, the second named",
                None,
                Some("https://one.example/fhir/Patient/p/_history/2"),
                vec![&p1v1, &p1v2],
                Subject::Resolved(1),
            ),
            (
                "absolute, only the first version held, the second named",
                None,
                Some("https://one.example/fhir/Patient/p/_history/2"),
                vec![&p1v1],
                Subject::Unresolved,
            ),
            (
                "absolute, two versions, no version named",
                None,
                Some("https://one.example/fhir/Patient/p"),
                vec![&p1v1, &p1v2],
                Subject::Ambiguous,
            ),
            (
                "relative at the relative's base, two versions, the first named",
                Some(rel_one.as_str()),
                Some("Patient/p/_history/1"),
                vec![&p1v2, &p1v1],
                Subject::Resolved(1),
            ),
            (
                "relative at the relative's base, two versions, no version named",
                Some(rel_one.as_str()),
                Some("Patient/p"),
                vec![&p1v1, &p1v2],
                Subject::Ambiguous,
            ),
            (
                "urn:uuid",
                None,
                Some("urn:uuid:7d1c0a52-1f0e-4c1a-9a8e-2b8c1f0e4c1a"),
                vec![&p1, &q],
                Subject::Resolved(1),
            ),
            (
                "urn:uuid, absent",
                None,
                Some("urn:uuid:00000000-0000-4000-8000-000000000000"),
                vec![&q],
                Subject::Unresolved,
            ),
            (
                "absent from a file with no Patient",
                None,
                Some("Patient/absent"),
                vec![],
                Subject::Unresolved,
            ),
            (
                "absent absolute, no Patient",
                None,
                Some("https://one.example/fhir/Patient/p"),
                vec![],
                Subject::Unresolved,
            ),
            (
                "other resource type",
                None,
                Some("Group/b"),
                vec![&bare],
                Subject::Unresolved,
            ),
            (
                "other type, same tail",
                None,
                Some("Practitioner/p"),
                vec![&p1],
                Subject::Unresolved,
            ),
            (
                "no reference, one Patient",
                None,
                None,
                vec![&bare],
                Subject::Resolved(0),
            ),
            ("no reference, no Patient", None, None, vec![], Subject::Absent),
            (
                "no reference, several Patients",
                None,
                None,
                vec![&p1, &q],
                Subject::Ambiguous,
            ),
            (
                "several share the id, no base",
                None,
                Some("Patient/p"),
                vec![&p1, &p2],
                Subject::Ambiguous,
            ),
            (
                "several share the id, base picks",
                Some(rel_one.as_str()),
                Some("Patient/p"),
                vec![&p1, &p2],
                Subject::Resolved(0),
            ),
            ("empty reference", None, Some(""), vec![&bare], Subject::Resolved(0)),
            (
                "health card resource:n",
                None,
                Some("resource:0"),
                vec![&card],
                Subject::Resolved(0),
            ),
            (
                "health card, another entry",
                None,
                Some("resource:1"),
                vec![&card],
                Subject::Unresolved,
            ),
            (
                "a fullUrl two Patients share",
                None,
                Some("https://one.example/fhir/Patient/p"),
                vec![&p1, &p1],
                Subject::Ambiguous,
            ),
            // round 5: a relative reference binds across bases only when the bases match
            (
                "one Patient with the id, at another base",
                Some(rel_one.as_str()),
                Some("Patient/p"),
                vec![&p2],
                Subject::Unresolved,
            ),
            (
                "one Patient with the id, at the relative's base",
                Some(rel_one.as_str()),
                Some("Patient/p"),
                vec![&p1],
                Subject::Resolved(0),
            ),
            (
                "one Patient with the id and no fullUrl, relative with a base",
                Some(rel_one.as_str()),
                Some("Patient/b"),
                vec![&bare],
                Subject::Resolved(0),
            ),
            // round 6: the no-`fullUrl` fallback stands only for the one Patient with the id
            (
                "one with no fullUrl beside one at another base",
                Some(rel_one.as_str()),
                Some("Patient/p"),
                vec![&p2, &unplaced],
                Subject::Ambiguous,
            ),
            (
                "one with no fullUrl beside one at another base, the other order",
                Some(rel_one.as_str()),
                Some("Patient/p"),
                vec![&unplaced, &p2],
                Subject::Ambiguous,
            ),
            (
                "one with no fullUrl beside one at the relative's base",
                Some(rel_one.as_str()),
                Some("Patient/p"),
                vec![&unplaced, &p1],
                Subject::Resolved(1),
            ),
            (
                "two with the id and no fullUrl",
                Some(rel_one.as_str()),
                Some("Patient/p"),
                vec![&unplaced, &unplaced],
                Subject::Ambiguous,
            ),
            (
                "several share the id, none at the relative's base",
                Some(rel_two.as_str()),
                Some("Patient/p"),
                vec![&p1, &p3],
                Subject::Unresolved,
            ),
            (
                "versioned, at the relative's base",
                Some(rel_one.as_str()),
                Some("Patient/p/_history/2"),
                vec![&p2v2, &p1v2],
                Subject::Resolved(1),
            ),
            // round 5: only `/_history/<one non-empty segment>` is a version
            (
                "empty version",
                None,
                Some("Patient/b/_history/"),
                vec![&bare],
                Subject::Unresolved,
            ),
            (
                "version with more segments",
                None,
                Some("Patient/b/_history/1/extra"),
                vec![&bare],
                Subject::Unresolved,
            ),
            (
                "absolute, empty version",
                None,
                Some("https://one.example/fhir/Patient/p/_history/"),
                vec![&p1],
                Subject::Unresolved,
            ),
            (
                "absolute, version with more segments",
                None,
                Some("https://one.example/fhir/Patient/p/_history/1/x"),
                vec![&p1],
                Subject::Unresolved,
            ),
            (
                "history without a version",
                None,
                Some("Patient/b/_history"),
                vec![&bare],
                Subject::Unresolved,
            ),
            (
                "trailing slash",
                None,
                Some("Patient/b/"),
                vec![&bare],
                Subject::Unresolved,
            ),
            ("contained", None, Some("#b"), vec![&bare], Subject::Unresolved),
            // round 6: the reference's `fullUrl` holds a Patient with another id
            (
                "a Patient at the reference's fullUrl with another id",
                Some(rel_one.as_str()),
                Some("Patient/p"),
                vec![&misfiled],
                Subject::Unresolved,
            ),
        ];
        for (shape, url, reference, patients, want) in cases {
            assert_eq!(
                resolve_patient(&relative(url, reference), "patient", &Patients::of(patients)),
                want,
                "{shape}"
            );
        }
        // #328 review round 5 (Gemini 2): base isolation belongs to the resolver. A referrer whose
        // `fullUrl` is a `urn:` sits at no server, and one whose RESTful `fullUrl` does not end with
        // its id sits at a server we cannot read: neither binds a Patient at a base by `Patient/<id>`
        let urn_rel = relative(Some("urn:uuid:5b0f2d1e-8f3a-4d2b-9c1e-0a7b6c5d4e3f"), Some("Patient/p"));
        let mut no_id = relative(Some(&rel_one), Some("Patient/p"));
        no_id.resource.as_object_mut().expect("an object").shift_remove("id");
        let urn_p = patient(Some("urn:uuid:3c2b1a09-8765-4f43-a210-fedcba987654"), "p");
        let plain_rel = relative(None, Some("Patient/p"));
        let urn_to_urn = relative(
            Some("urn:uuid:5b0f2d1e-8f3a-4d2b-9c1e-0a7b6c5d4e3f"),
            Some("urn:uuid:3c2b1a09-8765-4f43-a210-fedcba987654"),
        );
        let isolated: Vec<(&str, &Entry, Vec<&Entry>, Subject)> = vec![
            (
                "a urn:uuid referrer, a Patient at a base",
                &urn_rel,
                vec![&p2],
                Subject::Unresolved,
            ),
            (
                "a referrer whose resource has no id, a Patient at another base",
                &no_id,
                vec![&p2],
                Subject::Unresolved,
            ),
            (
                "a referrer whose resource has no id, a Patient at its base",
                &no_id,
                vec![&p1],
                Subject::Unresolved,
            ),
            // controls: a Patient that sits nowhere, or at no server either; a referrer with no
            // fullUrl, which crosses no base, binds the one Patient with the id wherever it sits
            (
                "a urn:uuid referrer, a Patient with no fullUrl",
                &urn_rel,
                vec![&unplaced],
                Subject::Resolved(0),
            ),
            (
                "a urn:uuid referrer, a urn:uuid Patient",
                &urn_rel,
                vec![&urn_p],
                Subject::Resolved(0),
            ),
            (
                "a referrer with no fullUrl, a urn:uuid Patient",
                &plain_rel,
                vec![&urn_p],
                Subject::Resolved(0),
            ),
            (
                "a referrer with no fullUrl, a Patient at a base",
                &plain_rel,
                vec![&p1],
                Subject::Resolved(0),
            ),
            (
                "a urn:uuid referrer, the Patient's urn:uuid",
                &urn_to_urn,
                vec![&urn_p],
                Subject::Resolved(0),
            ),
        ];
        for (shape, referrer, patients, want) in isolated {
            assert_eq!(
                resolve_patient(referrer, "patient", &Patients::of(patients)),
                want,
                "{shape}"
            );
        }
    }

    /// A relative that names its patient by identifier, with no reference, names the one Patient that
    /// carries that identifier: an identifier is an identity, never a missing reference, so the
    /// single-Patient fallback does not apply to it (#305 review round 6).
    #[test]
    fn a_patient_identifier_names_only_the_patient_that_carries_it() {
        let entry = |resource: Value| Entry {
            pointer: "/".into(),
            resource,
            full_url: None,
        };
        let patient =
            |id: &str, identifier: Value| entry(json!({"resourceType": "Patient", "id": id, "identifier": identifier}));
        let relative =
            |patient: Value| entry(json!({"resourceType": "FamilyMemberHistory", "id": "r", "patient": patient}));
        let reg = "urn:synthetic-register";
        let ana = patient("a", json!([{"system": reg, "value": "ana"}]));
        let ben = patient(
            "b",
            json!([{"system": reg, "value": "ben"}, {"system": "urn:other", "value": "x"}]),
        );
        let twin = patient("t", json!([{"system": reg, "value": "ana"}]));
        // a `|` inside a system or a value: joined with a delimiter, these two would be one key
        let pipe_value = patient("v", json!([{"system": "a", "value": "b|c"}]));
        let pipe_system = patient("s", json!([{"system": "a|b", "value": "c"}]));
        let by = |system: Option<&str>, value: &str| match system {
            Some(system) => json!({"identifier": {"system": system, "value": value}}),
            None => json!({"identifier": {"value": value}}),
        };
        type Case<'a> = (&'a str, Value, Vec<&'a Entry>, Subject);
        let cases: Vec<Case<'_>> = vec![
            (
                "another person's identifier, one Patient",
                by(Some(reg), "ben"),
                vec![&ana],
                Subject::Unresolved,
            ),
            (
                "its own identifier, one Patient",
                by(Some(reg), "ana"),
                vec![&ana],
                Subject::Resolved(0),
            ),
            (
                "the identifier of the second Patient",
                by(Some(reg), "ben"),
                vec![&ana, &ben],
                Subject::Resolved(1),
            ),
            (
                "any identifier the Patient carries",
                by(Some("urn:other"), "x"),
                vec![&ana, &ben],
                Subject::Resolved(1),
            ),
            (
                "two Patients carry it",
                by(Some(reg), "ana"),
                vec![&ana, &twin],
                Subject::Ambiguous,
            ),
            (
                "the value under another system",
                by(Some("urn:other"), "ana"),
                vec![&ana],
                Subject::Unresolved,
            ),
            (
                "no system is not a wildcard",
                by(None, "ana"),
                vec![&ana],
                Subject::Unresolved,
            ),
            (
                "an identifier with no value",
                json!({"identifier": {"system": reg}}),
                vec![&ana],
                Subject::Unresolved,
            ),
            (
                "an identifier, no Patient in the file",
                by(Some(reg), "ana"),
                vec![],
                Subject::Unresolved,
            ),
            (
                "a `|` in the system is not a `|` in the value",
                by(Some("a|b"), "c"),
                vec![&pipe_value, &pipe_system],
                Subject::Resolved(1),
            ),
            (
                "a `|` in the value is not a `|` in the system",
                by(Some("a"), "b|c"),
                vec![&pipe_value, &pipe_system],
                Subject::Resolved(0),
            ),
            // #328 review round 5 (Gemini 7): a display alone names someone the file cannot tell
            // apart, never the file's only Patient
            (
                "a display alone, one Patient",
                json!({"display": "Someone Else"}),
                vec![&ana],
                Subject::Unresolved,
            ),
            // controls: with no identity at all, the file's only Patient, or the file's own person
            ("no identity, one Patient", json!({}), vec![&ana], Subject::Resolved(0)),
            (
                "an empty display, one Patient",
                json!({"display": " "}),
                vec![&ana],
                Subject::Resolved(0),
            ),
            ("no identity, no Patient", json!({}), vec![], Subject::Absent),
        ];
        for (shape, subject, patients, want) in cases {
            assert_eq!(
                resolve_patient(&relative(subject), "patient", &Patients::of(patients)),
                want,
                "{shape}"
            );
        }
    }

    /// The Patient a file is about is resolved once ([`file_subject`]) and both the bundle's identity
    /// and the relatives it vouches for read it (#328 review round 4). Each case is one the two used to
    /// answer apart: an identifier-only subject, the same `Patient.id` at two bases, and a file with no
    /// Composition subject and several Patients, which is about no one rather than its first Patient.
    /// Round 5: a subject the file does not hold stays unresolved, never absent; every Composition
    /// counts; a display alone resolves no one.
    #[test]
    fn a_file_is_about_the_one_patient_its_subject_names() {
        let entry = |url: Option<&str>, resource: Value| Entry {
            pointer: "/".into(),
            resource,
            full_url: url.map(str::to_string),
        };
        let one = "https://one.example/fhir";
        let two = "https://two.example/fhir";
        let lucia = entry(
            None,
            json!({"resourceType": "Patient", "id": "lucia",
                   "identifier": [{"system": "urn:synthetic-register", "value": "lucia-1"}]}),
        );
        let alex = entry(
            None,
            json!({"resourceType": "Patient", "id": "alex",
                   "identifier": [{"system": "urn:mrn", "value": "alex-1"}]}),
        );
        let p_one = entry(
            Some(&format!("{one}/Patient/p")),
            json!({"resourceType": "Patient", "id": "p"}),
        );
        let p_two = entry(
            Some(&format!("{two}/Patient/p")),
            json!({"resourceType": "Patient", "id": "p"}),
        );
        let pipe_value = entry(
            None,
            json!({"resourceType": "Patient", "id": "v", "identifier": [{"system": "a", "value": "b|c"}]}),
        );
        let pipe_system = entry(
            None,
            json!({"resourceType": "Patient", "id": "s", "identifier": [{"system": "a|b", "value": "c"}]}),
        );
        let composition = |url: Option<&str>, subject: Option<Value>| {
            let mut c = json!({"resourceType": "Composition", "id": "c"});
            if let Some(subject) = subject {
                c["subject"] = subject;
            }
            entry(url, c)
        };
        let at_one = format!("{one}/Composition/c");
        // what the case shows, the file's entries, the answer
        type Case<'a> = (&'a str, Vec<&'a Entry>, Subject);
        let by_identifier = composition(
            None,
            Some(json!({"identifier": {"system": "urn:mrn", "value": "alex-1"}})),
        );
        let by_reference = composition(Some(&at_one), Some(json!({"reference": "Patient/p"})));
        let absent = composition(None, Some(json!({"reference": "Patient/bruno"})));
        let no_subject = composition(None, None);
        let null_subject = composition(None, Some(Value::Null));
        let pipe = composition(None, Some(json!({"identifier": {"system": "a|b", "value": "c"}})));
        let of_lucia = composition(None, Some(json!({"reference": "Patient/lucia"})));
        let of_alex = composition(None, Some(json!({"reference": "Patient/alex"})));
        let display = composition(None, Some(json!({"display": "Someone Else"})));
        let cases: Vec<Case<'_>> = vec![
            (
                "an identifier-only subject",
                vec![&lucia, &alex, &by_identifier],
                Subject::Resolved(1),
            ),
            (
                "the same Patient.id at two bases, read at the Composition's base",
                vec![&p_one, &p_two, &by_reference],
                Subject::Resolved(0),
            ),
            (
                "the same Patient.id at two bases, the Composition at the other",
                vec![&p_two, &p_one, &by_reference],
                Subject::Resolved(1),
            ),
            ("no Composition, two Patients", vec![&alex, &lucia], Subject::Ambiguous),
            (
                "a Composition with no subject, two Patients",
                vec![&alex, &lucia, &no_subject],
                Subject::Ambiguous,
            ),
            (
                "a null subject, two Patients",
                vec![&alex, &lucia, &null_subject],
                Subject::Ambiguous,
            ),
            (
                "a subject the file does not hold",
                vec![&lucia, &absent],
                Subject::Unresolved,
            ),
            (
                "a `|` inside a system",
                vec![&pipe_value, &pipe_system, &pipe],
                Subject::Resolved(1),
            ),
            // #328 review round 5: an unresolved subject is not an absent one, even with no Patient
            (
                "a subject the file does not hold, no Patient",
                vec![&absent],
                Subject::Unresolved,
            ),
            // Gemini 1: every Composition counts, not the first
            (
                "two Compositions naming two Patients",
                vec![&lucia, &alex, &of_lucia, &of_alex],
                Subject::Ambiguous,
            ),
            (
                "a Composition with no subject, then one naming a Patient the file does not hold",
                vec![&lucia, &no_subject, &absent],
                Subject::Ambiguous,
            ),
            // Gemini 7: a display alone
            (
                "a display alone, one Patient",
                vec![&lucia, &display],
                Subject::Unresolved,
            ),
            // controls: two Compositions that agree; the only Patient of a file with no subject; no
            // Patient at all
            (
                "two Compositions naming the same Patient",
                vec![&lucia, &alex, &of_alex, &of_alex],
                Subject::Resolved(1),
            ),
            ("no Composition, one Patient", vec![&alex], Subject::Resolved(0)),
            (
                "a Composition with no subject, one Patient",
                vec![&no_subject, &lucia],
                Subject::Resolved(0),
            ),
            ("no Patient", vec![&no_subject], Subject::Absent),
            ("no Patient, no Composition", vec![], Subject::Absent),
        ];
        for (shape, entries, want) in cases {
            let entries: Vec<Entry> = entries.into_iter().cloned().collect();
            let patients = Patients::of(entries.iter().filter(|e| e.rtype() == "Patient").collect());
            assert_eq!(file_subject(&entries, &patients), want, "{shape}");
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
