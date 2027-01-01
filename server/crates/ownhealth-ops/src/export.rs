//! Full export of one profile (`export/__init__.py`): FHIR R4 NDJSON plus the original files, in
//! one zip. A UI action behind step-up auth; never an MCP tool (mcp.md 9.2, security-privacy.md 12).
//!
//! ```text
//! export-manifest.json                  format, versions, and sha256 + size of every entry
//! fhir/Patient.ndjson                   the person
//! fhir/<ResourceType>.ndjson            every clinical row, all lifecycle states (meta.tag says which)
//! fhir/DocumentReference.ndjson         one per document, pointing at files/
//! fhir/Provenance.ndjson                one per src id: which facts it backs, document, page, bbox
//! files/<sha256>/<filename>             the original uploads, byte for byte
//! genome/<dataset>/...                  genome-facts.json, the VCF and its index
//! ownhealth/<table>.ndjson              rows with no FHIR shape (wearables, notes, findings, review, audit)
//! ```
//!
//! Rows stream from Postgres into the zip, and files stream from the blob store, so memory stays flat:
//! each NDJSON file builds in a spooled temp file (memory up to 8 MB, then disk) and is copied in when
//! the export finishes; files from the blob store go straight in.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Seek, Write};

use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use futures::TryStreamExt;
use ownhealth_core::access;
use ownhealth_core::blobs::{BlobError, BlobOwner, BlobStore};
use ownhealth_core::cycle_reach::ProfileIds;
use ownhealth_core::family::{self, FamilyCondition};
use ownhealth_core::health_log;
use ownhealth_core::import_total;
use ownhealth_core::pyjson::{py_date, py_isoformat_utc};
use ownhealth_core::{Error, Result};
use ownhealth_genome::clinvar::{events_not_read_of_age, without_events};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::types::Json;
use sqlx::{AssertSqlSafe, PgConnection, Row};
use tempfile::SpooledTempFile;
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

mod review_items;
mod withheld;

use review_items::{Caller, Items, without_internal_fields};
use withheld::{Withheld, shown_for_a_minor};

pub const FORMAT: &str = "ownhealth.export/v1";
pub const LIFECYCLE_TAG: &str = "urn:ownhealth:lifecycle";
/// Not part of a person's export: access control and secrets, inbox configuration (v0.2: token hashes,
/// secret references, routing rules), calendar feed tokens (v0.3), inbox bookkeeping (what an inbox
/// already handed over, so it never imports it twice: message and Paperless ids, folder keys, file
/// hashes), SMART Health Links (v1.0: id hashes, passcode hashes, ciphertext), DICOM upload bookkeeping
/// (v1.0: which stored zip each imaging import read; the studies themselves are `imaging_study`),
/// break-glass contacts, requests and the owner's notices (v1.0: access control), and tables that only
/// repeat the profile. MCP receipts and staged import transfers are tied to an access token.
/// Staged bytes enter the profile record only through document intake. The profile archive
/// includes cycle records in every lifecycle state. The shared-relative routing state (which stay of a
/// file fed which household ancestor, and which ancestor a stream means) is household bookkeeping:
/// it names other people and files that moved to other profiles, and nothing reads it back; the
/// profile's relatives leave through the family files below (#305). `amended_row_original` is a second copy of a
/// waiting row, for a changed date order: the review item says what waits, and nothing reads the copy back (#647).
/// `clinvar_alert` says which reader an alert is for (#600). An alert names its genome file, so an archive holds the
/// alerts of its own reader only together with the genome files. A minor's archive has no genome file and no alert.
const SKIP_RAW: [&str; 23] = [
    "amended_row_original",
    "imaging_import",
    "profile",
    "break_glass_contact",
    "break_glass_request",
    "notification_outbox",
    "profile_grant",
    "profile_key",
    "api_token",
    "mcp_receipt",
    "import_transfer",
    "import_transfer_chunk",
    "calendar_feed",
    "clinvar_alert",
    "sender_rule",
    "shl",
    "source",
    "source_item",
    "family_document_placement",
    "family_publication",
    "family_source_binding",
    "wearable_derivation",
    "wearable_derived_day",
];
/// These name the person `patient`, not `subject`.
const PATIENT_FIELD: [&str; 4] = [
    "AllergyIntolerance",
    "EpisodeOfCare",
    "FamilyMemberHistory",
    "Immunization",
];

/// What the manifest says for an adult with genome data while the app's switch is off, whatever the
/// genome holds.
const GENOME_SWITCH_OFF: &str = "Sensitive genome results and original genome files are not part of this archive, \
    because the switch that shows them in the app is off. The line is the same whether or not there are any. The \
    owner of the profile can turn the switch on and export again.";
/// What the manifest of every minor's archive says, with or without genome data.
const MINOR_GENOME: &str = "Until the age of majority, an archive holds no original genome file, and no sensitive, \
    adult-onset or carrier genome finding.";

const GENOME_FILES: [(&str, &str); 4] = [
    ("facts_blob", "genome-facts.json"),
    ("vcf_blob", "genome.vcf.gz"),
    ("tbi_blob", "genome.vcf.gz.tbi"),
    ("coverage_blob", "coverage.bin"),
];

fn zip_err(e: zip::result::ZipError) -> Error {
    Error::Io(io::Error::other(e))
}

fn safe_name(name: Option<&str>) -> String {
    let base = name.unwrap_or("").rsplit('/').next().unwrap_or("");
    let cleaned = Regex::new(r"[^A-Za-z0-9._-]+")
        .map(|re| re.replace_all(base, "_").into_owned())
        .unwrap_or_default();
    let trimmed: String = cleaned.trim_matches(['.', '_']).chars().take(80).collect();
    if trimmed.is_empty() { "file".into() } else { trimmed }
}

/// Python's `json.dumps(..., ensure_ascii=True)` on top of serde_json's output: non-ASCII only
/// occurs inside strings, so escaping every such character there is exact.
fn ensure_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut buf = [0u16; 2];
            for u in c.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    out
}

fn zip_time(now: DateTime<Utc>) -> zip::DateTime {
    zip::DateTime::from_date_and_time(
        u16::try_from(now.year()).unwrap_or(1980),
        now.month() as u8,
        now.day() as u8,
        now.hour() as u8,
        now.minute() as u8,
        now.second() as u8,
    )
    .unwrap_or_default()
}

struct Lines {
    buf: SpooledTempFile,
    hash: Sha256,
    lines: u64,
    bytes: u64,
}

/// Writes zip entries and remembers sha256, size and line count for the manifest. Every line passes
/// the reader's reach: a line that names an id of the cycle history, or of a sensitive record, the
/// reader may not see is never written ([`ownhealth_core::cycle_reach::ProfileIds`]), whichever table or file it is for.
struct Writer<W: Write + Seek> {
    zip: ZipWriter<W>,
    files: Vec<Value>,
    paths: HashSet<String>,
    open: BTreeMap<String, Lines>,
    hidden: ProfileIds,
}

impl<W: Write + Seek> Writer<W> {
    fn new(out: W, hidden: ProfileIds) -> Self {
        Writer {
            zip: ZipWriter::new(out),
            files: Vec::new(),
            paths: HashSet::new(),
            open: BTreeMap::new(),
            hidden,
        }
    }

    /// Write one line; false when the line names a hidden id and was left out (count only written lines).
    fn line(&mut self, path: &str, obj: &Value) -> Result<bool> {
        if self.hidden.names(obj) {
            return Ok(false);
        }
        let mut data = serde_json::to_vec(obj)?;
        data.push(b'\n');
        let l = self.open.entry(path.to_string()).or_insert_with(|| Lines {
            buf: SpooledTempFile::new(8 << 20),
            hash: Sha256::new(),
            lines: 0,
            bytes: 0,
        });
        l.buf.write_all(&data)?;
        l.hash.update(&data);
        l.lines += 1;
        l.bytes += data.len() as u64;
        Ok(true)
    }

    /// Make sure the file exists in the zip even when no line is written (Python opened it eagerly).
    fn touch(&mut self, path: &str) {
        self.open.entry(path.to_string()).or_insert_with(|| Lines {
            buf: SpooledTempFile::new(8 << 20),
            hash: Sha256::new(),
            lines: 0,
            bytes: 0,
        });
    }

    fn deflated() -> SimpleFileOptions {
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(zip_time(Utc::now()))
            .large_file(true)
    }

    fn close_lines(&mut self) -> Result<()> {
        for (path, mut l) in std::mem::take(&mut self.open) {
            l.buf.rewind()?;
            self.zip.start_file(path.as_str(), Self::deflated()).map_err(zip_err)?;
            io::copy(&mut l.buf, &mut self.zip)?;
            self.files.push(json!({
                "path": path, "sha256": hex::encode(l.hash.finalize()), "bytes": l.bytes, "lines": l.lines,
            }));
        }
        Ok(())
    }

    /// Copy one blob in. False when the store does not have it (the caller records the gap).
    fn blob(&mut self, path: &str, blobs: &BlobStore, owner: BlobOwner, sha: &str) -> Result<bool> {
        if self.paths.contains(path) {
            return Ok(true);
        }
        // opened before the zip entry, so a vanished blob leaves no stub
        let mut src = match blobs.open_seek(owner, sha) {
            Ok(f) => f,
            Err(BlobError::NotFound) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        self.paths.insert(path.to_string());
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(zip_time(Utc::now()))
            .large_file(true);
        self.zip.start_file(path, opts).map_err(zip_err)?;
        let (mut h, mut size) = (Sha256::new(), 0u64);
        let mut chunk = vec![0u8; 1 << 20];
        loop {
            let n = src.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            self.zip.write_all(&chunk[..n])?;
            h.update(&chunk[..n]);
            size += n as u64;
        }
        self.files
            .push(json!({"path": path, "sha256": hex::encode(h.finalize()), "bytes": size, "source_blob": sha}));
        Ok(true)
    }

    fn finish(mut self, manifest: &Value) -> Result<W> {
        let text = ensure_ascii(&serde_json::to_string_pretty(manifest)?);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(zip_time(Utc::now()));
        self.zip.start_file("export-manifest.json", opts).map_err(zip_err)?;
        self.zip.write_all(text.as_bytes())?;
        self.zip.finish().map_err(zip_err)
    }
}

/// (tables with a FHIR column, other tables) among those with a profile_id column. A partition
/// (`wearable_sample` past OWNHEALTH_PARTITION_ROWS, ownhealth-ops partition.rs) is read through its
/// parent, never as a file of its own.
async fn tables(conn: &mut PgConnection) -> Result<(Vec<String>, Vec<String>)> {
    let rows: Vec<(String, bool)> = sqlx::query_as(
        "select c.table_name::text, bool_or(f.column_name is not null) as has_fhir from information_schema.columns c \
         join information_schema.tables t on t.table_schema = c.table_schema and t.table_name = c.table_name \
         left join information_schema.columns f on f.table_schema = c.table_schema \
          and f.table_name = c.table_name and f.column_name = 'fhir' \
         where c.table_schema = current_schema() and c.column_name = 'profile_id' and t.table_type = 'BASE TABLE' \
         and not exists (select 1 from pg_catalog.pg_class k where k.relispartition \
          and k.oid = to_regclass(format('%I.%I', c.table_schema, c.table_name))) \
         group by c.table_name order by c.table_name",
    )
    .fetch_all(&mut *conn)
    .await?;
    let keep = |(t, _): &&(String, bool)| !SKIP_RAW.contains(&t.as_str());
    let fhir = rows
        .iter()
        .filter(keep)
        .filter(|(_, f)| *f)
        .map(|(t, _)| t.clone())
        .collect();
    let raw = rows
        .iter()
        .filter(keep)
        .filter(|(table, f)| !*f || health_log::kind_for_table(table).is_some())
        .map(|(t, _)| t.clone())
        .collect();
    Ok((fhir, raw))
}

async fn columns(conn: &mut PgConnection, table: &str) -> Result<HashSet<String>> {
    let cols: Vec<String> = sqlx::query_scalar(
        "select column_name::text from information_schema.columns where table_schema = current_schema() \
         and table_name = $1",
    )
    .bind(table)
    .fetch_all(&mut *conn)
    .await?;
    Ok(cols.into_iter().collect())
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// A float4 as psycopg returned it (parsed from Postgres' shortest text) and Python printed it.
fn py_float(v: f32) -> String {
    ownhealth_core::pyjson::f32_json(v).to_string()
}

/// `json.dumps({"document_id": ..., "page": ..., "bbox": ...})` with Python's default separators.
/// Whether a linked row names, as its `document_id`, a document the archive did not write: such a
/// row would point at nothing, so the archive leaves it out.
fn names_unexported(row: &Value, exported_docs: &HashSet<Uuid>) -> bool {
    row.get("document_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .is_some_and(|doc_id| !exported_docs.contains(&doc_id))
}

/// Whether the archive wrote the document that `id` names.
fn exported(id: &Value, exported_docs: &HashSet<Uuid>) -> bool {
    id.as_str()
        .and_then(|id| id.parse().ok())
        .is_some_and(|id| exported_docs.contains(&id))
}

fn location(document_id: Uuid, page: Option<i32>, bbox: Option<&[f32]>) -> String {
    let page = page.map_or_else(|| "null".into(), |p| p.to_string());
    let bbox = bbox.map_or_else(
        || "null".into(),
        |b| format!("[{}]", b.iter().map(|v| py_float(*v)).collect::<Vec<_>>().join(", ")),
    );
    format!("{{\"document_id\": \"{document_id}\", \"page\": {page}, \"bbox\": {bbox}}}")
}

/// Run blocking file work (blob copies, deflate) without stalling the async runtime. On the
/// multi-thread runtime `serve` uses, the worker hands its other tasks to another thread first;
/// on a current-thread runtime (unit tests) `block_in_place` would panic, so it runs inline.
pub fn blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// The documents a queued change names inside its payload: the ones the reviewer must open, and the
/// attachment edits of its draft that hold a document id rather than a handle.
fn proposal_evidence(payload: Option<&Value>) -> impl Iterator<Item = Uuid> + '_ {
    let required = payload.and_then(|p| p.get("required_documents"));
    let fields = payload.and_then(|p| p.pointer("/draft/fields"));
    let drafted = ["attach_document_ids", "detach_document_ids"]
        .into_iter()
        .filter_map(move |key| fields.and_then(|f| f.get(key)));
    required
        .into_iter()
        .chain(drafted)
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|s| Uuid::parse_str(s).ok())
}

fn bump(counts: &mut Map<String, Value>, key: &str, by: u64) {
    let n = counts.get(key).and_then(Value::as_u64).unwrap_or(0);
    counts.insert(key.to_string(), json!(n + by));
}

/// A stored `resourceType` names a zip entry (`fhir/<type>.ndjson`), so only a plain FHIR type
/// name (ASCII letters and digits) is used; anything else (`../../x`) exports as `Basic`.
fn safe_resource_type(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric())
}

fn panel_members_for_status(
    active_components: &[(String, String, Option<String>)],
    root_status: Option<&str>,
) -> Vec<Value> {
    let mut parts: Vec<&str> = Vec::new();
    for (part, _, _) in active_components {
        if !parts.contains(&part.as_str()) {
            parts.push(part.as_str());
        }
    }
    let mut out = Vec::new();
    for part in parts {
        let matching: Vec<Value> = active_components
            .iter()
            .filter(|(p, _, s)| {
                p == part
                    && match root_status {
                        Some("current") => s.as_deref().is_none_or(|st| st == "current"),
                        Some(rs) => s.as_deref() == Some(rs),
                        None => true,
                    }
            })
            .map(|(_, r, _)| json!({"reference": r}))
            .collect();
        if !matching.is_empty() || matches!(root_status, None | Some("current")) {
            out.extend(matching);
        } else {
            // When rederive supersedes a root (and possibly other parts) while this component
            // part remains current, keep the historical root linked to this part's current row.
            out.extend(
                active_components
                    .iter()
                    .filter(|(p, _, s)| p == part && s.as_deref().is_none_or(|st| st == "current"))
                    .map(|(_, r, _)| json!({"reference": r})),
            );
        }
    }
    out
}

fn merge_has_member(obj: &mut Map<String, Value>, members: Vec<Value>) {
    if members.is_empty() {
        return;
    }
    let existing = match obj.get("hasMember") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let mut merged: Vec<Value> = Vec::with_capacity(existing.len() + members.len());
    for m in existing.into_iter().chain(members) {
        let m_ref = m.get("reference").and_then(Value::as_str);
        let dup = merged
            .iter()
            .any(|e| match (e.get("reference").and_then(Value::as_str), m_ref) {
                (Some(a), Some(b)) => a == b,
                _ => e == &m,
            });
        if !dup {
            merged.push(m);
        }
    }
    obj.insert("hasMember".into(), Value::Array(merged));
}

/// Fixed UUID v5 namespace for valueless split-panel wrapper Observations.
const PANEL_WRAPPER_NAMESPACE: Uuid = Uuid::from_bytes([
    0x7a, 0x3e, 0x8b, 0x1c, 0x4d, 0x92, 0x4f, 0x6a, 0x81, 0x2b, 0x5c, 0x9e, 0x3f, 0x0a, 0x6d, 0x41,
]);

/// Deterministic UUID v5 for a valueless split-panel wrapper Observation derived from
/// `(src_id, original FHIR id)`, so repeated exports are stable and repeated imports of the same
/// panel bundle never collide on the raw original FHIR id.
fn panel_wrapper_id(src_id: &str, orig_id: &str) -> String {
    let name = format!("{src_id}:{orig_id}");
    Uuid::new_v5(&PANEL_WRAPPER_NAMESPACE, name.as_bytes()).to_string()
}

#[cfg(test)]
mod panel_wrapper_id_tests {
    use super::*;

    #[test]
    fn panel_wrapper_id_is_deterministic_namespaced_uuid_v5() {
        let a = panel_wrapper_id("src_1", "bp-panel");
        let b = panel_wrapper_id("src_1", "bp-panel");
        assert_eq!(a, b, "wrapper id must be deterministic");
        let parsed = Uuid::parse_str(&a).expect("valid UUID");
        assert_eq!(parsed.get_version_num(), 5, "wrapper id must be RFC 4122 UUID v5");
        assert_eq!(
            a,
            Uuid::new_v5(&PANEL_WRAPPER_NAMESPACE, b"src_1:bp-panel").to_string(),
            "wrapper id must use Uuid::new_v5 with PANEL_WRAPPER_NAMESPACE"
        );
        assert_ne!(a, panel_wrapper_id("src_2", "bp-panel"));
        assert_ne!(a, panel_wrapper_id("src_1", "other-panel"));
    }
}

/// Write the full export of one profile into `out` and return the manifest. `out` is written to,
/// never stored: the export does not land in the blob store or in backups.
///
/// What an archive holds beyond the rows every manager of the profile exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportReach {
    /// The cycle history: its rows ([`CYCLE_TABLES`]), the originals of its CSV imports, the sources
    /// behind them, and the proposed cycle changes. Only for a caller whose own grant reads it
    /// (`access::CYCLE_DATA`). Without it the archive looks as if the profile held none: the cycle
    /// tables' files are left out, and no line of any other file names an id of the history
    /// (`cycle_reach::ProfileIds`, applied by the writer to every line).
    pub cycle: bool,
    /// CGM-backed cycle records: only for a caller whose own grant reads both cycle history
    /// (`access::CYCLE_DATA`) and wearables (`read:wearables`). Without it, CGM-backed cycle
    /// records and their provenance are left out while ordinary cycle data still follows `cycle`.
    pub cycle_cgm: bool,
    /// Caller's wearable scopes `(read:wearables, sensitive read:wearables)` for derived wearable records.
    pub wearables: (bool, bool),
    /// Whether the caller may read sensitive lab results. Without it, every lab result a pregnancy
    /// could change is exported unassessed, whether or not one is recorded.
    pub sensitive_labs: bool,
    /// The same for vital signs, surveys and exams (`read:vitals`).
    pub sensitive_vitals: bool,
    /// Whether the caller may read sensitive records (`read:records`): pregnancies, and conditions,
    /// medicines, doses, visits, notes, relatives and the other records that carry a privacy label.
    /// Without it, as without any of the other sensitive reads for its own kind of data, the archive
    /// holds none of them and no line that names one.
    pub sensitive_records: bool,
    /// The same for the notes `read:summary` opens (`notes::LEGACY_NOTE_KINDS`).
    pub sensitive_summary: bool,
    /// The same for the genome (`read:genome`): sensitive findings and changes. They open as on the
    /// genome page, so the app's switch must be on too, for the owner as well.
    pub sensitive_genome: bool,
    /// The original genome files, which hold every finding: by the file route's own rule
    /// (`documents::genome_document_refusal`).
    pub genome_files: bool,
    /// Whether the switch that shows sensitive genome data to this caller is on.
    pub genome_switch: bool,
    /// What `sensitive_genome` would be with the switch on.
    pub genome_granted: bool,
    /// What `genome_files` would be with the switch on.
    pub genome_files_granted: bool,
    /// Whether the person is a minor. The exporter sets it from the profile (`for_person`), whatever
    /// the caller asks for: nobody reads a minor's sensitive, adult-onset and carrier findings, nor the
    /// genome files, which hold them.
    pub minor: bool,
    /// Whether a FHIR, C-CDA, Apple Health or health card file keeps the breakdown of its import: only for a caller
    /// who may open every file of the household (`import_total::opens_every_file`). Without it the file's row holds
    /// the total alone.
    pub import_breakdown: bool,
}

impl ExportReach {
    /// Every row of the profile.
    pub const FULL: ExportReach = ExportReach {
        cycle: true,
        cycle_cgm: true,
        wearables: (true, true),
        sensitive_labs: true,
        sensitive_vitals: true,
        sensitive_records: true,
        sensitive_summary: true,
        sensitive_genome: true,
        genome_files: true,
        genome_switch: true,
        genome_granted: true,
        genome_files_granted: true,
        minor: false,
        import_breakdown: true,
    };

    /// What the caller's own grant reads (`Permission::own_has`, as a change needs it), and for the
    /// genome what the app shows. One permission does not tell whether the caller opens the whole household, so
    /// `import_breakdown` is off: the export route sets it.
    pub fn of(perm: &ownhealth_core::access::Permission) -> ExportReach {
        let own = perm.own_only();
        let genome_switch = own.genome_switch();
        ExportReach {
            cycle: own.has(ownhealth_core::access::CYCLE_DATA),
            cycle_cgm: own.has(ownhealth_core::access::CYCLE_DATA) && own.has("read:wearables"),
            wearables: (own.has("read:wearables"), own.may_read_sensitive("read:wearables")),
            sensitive_labs: own.may_read_sensitive("read:labs"),
            sensitive_vitals: own.may_read_sensitive("read:vitals"),
            sensitive_records: own.may_read_sensitive("read:records"),
            sensitive_summary: own.may_read_sensitive("read:summary"),
            sensitive_genome: own.opens_sensitive_genome(genome_switch),
            // the exporter applies the minor rule (`for_person`)
            genome_files: ownhealth_core::documents::genome_document_refusal(&own, genome_switch, false).is_none(),
            genome_switch,
            genome_granted: own.opens_sensitive_genome(true),
            genome_files_granted: ownhealth_core::documents::genome_document_refusal(&own, true, false).is_none(),
            minor: false,
            import_breakdown: false,
        }
    }

    /// The same reach on this person's data: a minor's genome opens as if no one read the sensitive part.
    /// The switch is off until someone turns it on, so without genome data it decides nothing.
    /// `known_genome` says whether the profile has genome data this caller may know of, `any_genome`
    /// whether it has any.
    fn for_person(self, minor: bool, known_genome: bool, any_genome: bool) -> ExportReach {
        let sensitive_genome = if known_genome {
            self.sensitive_genome
        } else {
            self.genome_granted
        };
        ExportReach {
            sensitive_genome: sensitive_genome && !minor,
            genome_files: (self.genome_files || !any_genome) && !minor,
            minor,
            ..self
        }
    }

    /// The findings and the ClinVar changes this archive leaves out, as a condition on their flags.
    fn hidden_genome(self) -> Option<&'static str> {
        if self.minor {
            Some("(sensitive or adult_onset or carrier)")
        } else if !self.sensitive_genome {
            Some("sensitive")
        } else {
            None
        }
    }

    /// [`ExportReach::hidden_genome`] for one finding.
    fn hides_finding(self, row: &ownhealth_genome::findings::FindingRow) -> bool {
        if self.minor {
            row.sensitive || row.adult_onset || row.carrier
        } else {
            row.sensitive && !self.sensitive_genome
        }
    }

    /// Whether the caller may know how many sensitive facts a read left out. The minor rule decides about a
    /// minor's genome findings (`shown_for_a_minor`).
    fn counts_sensitive(self) -> bool {
        ExportReach {
            sensitive_genome: self.sensitive_genome || self.minor,
            ..self
        }
        .reads_all_sensitive()
    }

    /// Whether the caller may read a sensitive result of `category`, by the rule of every other read.
    fn reads_sensitive_result(self, category: &str) -> bool {
        self.reads_sensitive(ownhealth_core::observations::category_scope(category))
    }

    /// Whether the caller may read sensitive data of `scope`.
    fn reads_sensitive(self, scope: &str) -> bool {
        match scope {
            "read:labs" => self.sensitive_labs,
            "read:vitals" => self.sensitive_vitals,
            "read:wearables" => self.wearables.1,
            "read:genome" => self.sensitive_genome,
            "read:summary" => self.sensitive_summary,
            _ => self.sensitive_records,
        }
    }

    fn reads_all_sensitive(self) -> bool {
        self.sensitive_labs
            && self.sensitive_vitals
            && self.wearables.1
            && self.sensitive_genome
            && self.sensitive_summary
            && self.sensitive_records
    }

    /// Whether the archive holds a document that needs `scope` (`documents::scope_for`): the cycle
    /// key follows `cycle`; every other document goes to every manager of the profile, unless it holds
    /// sensitive data the caller may not read.
    pub fn opens(self, scope: &str) -> bool {
        match scope {
            s if s == ownhealth_core::access::CYCLE_DATA => self.cycle,
            _ => true,
        }
    }
}

/// The tables of the cycle history.
pub const CYCLE_TABLES: [&str; 3] = ["cycle_entry", "cycle_interval", "cycle_source_link"];

/// The export runs several queries (FHIR tables, documents, sources). For a consistent archive
/// the caller passes a connection inside a `repeatable read` transaction, so a concurrent import
/// cannot add a source whose document the export already skipped.
pub async fn export_profile<W: Write + Seek>(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    profile_id: Uuid,
    out: W,
    fmt: &str,
) -> Result<Value> {
    export_profile_for(conn, blobs, profile_id, out, fmt, ExportReach::FULL).await
}

/// Export derived records from the same profile snapshot, with the caller's wearable scopes.
/// The administrative export uses both scopes.
pub async fn export_profile_with_wearables<W: Write + Seek>(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    profile_id: Uuid,
    out: W,
    fmt: &str,
    wearables_access: (bool, bool),
) -> Result<Value> {
    export_profile_for(
        conn,
        blobs,
        profile_id,
        out,
        fmt,
        ExportReach {
            wearables: wearables_access,
            ..ExportReach::FULL
        },
    )
    .await
}

/// A result the archive holds unassessed because of a pregnancy band: its basis, the flag its source
/// sent when the caller may read it, and what names the part of its resource its value came from (its import reference and LOINC
/// code).
struct Unjudged {
    basis: Option<ownhealth_normalize::RefBasis>,
    sent: Option<String>,
    import_ref: Option<String>,
    loinc: Option<String>,
}

/// The results the archive holds unassessed, by id, with their FHIR form left unjudged
/// ([`ownhealth_normalize::unjudge_fhir`]). A stored result is judged as if no pregnancy were
/// recorded (issue 517), so the rule of every other read
/// ([`ownhealth_normalize::show_judgements`]) is applied here: a caller who may not read sensitive
/// results of its category gets each result a pregnancy could change unassessed, recorded or not, so
/// the archive tells no pregnancy apart; any other caller, only those a recorded one covers.
async fn unjudged_in_pregnancy(
    conn: &mut PgConnection,
    profile_id: Uuid,
    reach: ExportReach,
) -> Result<HashMap<String, Unjudged>> {
    type Judged = (
        String,
        String,
        Option<String>,
        Option<Json<Option<ownhealth_normalize::RefBasis>>>,
        Option<String>,
        NaiveDate,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let days = ownhealth_normalize::PregnantDays::load(&mut *conn, profile_id, None).await?;
    if days.is_empty() && reach.sensitive_labs && reach.sensitive_vitals && reach.wearables.1 {
        return Ok(HashMap::new());
    }
    let rows: Vec<Judged> = sqlx::query_as(
        "select o.id::text, o.category, o.printed_ref_range, o.ref_basis, o.printed_flag, \
                coalesce(o.effective_date, (o.effective_at at time zone 'UTC')::date), p.sex_at_birth, \
                s.import_ref, o.loinc \
         from observation o join profile p on p.id = o.profile_id left join src s on s.id = o.src_id \
         where o.profile_id = $1",
    )
    .bind(profile_id)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(id, category, range, basis, printed_flag, day, sex, import_ref, loinc)| {
                let basis = basis.and_then(|Json(basis)| basis);
                let sensitive = reach.reads_sensitive_result(&category);
                let unjudged = (!sensitive || days.covers(day))
                    && ownhealth_normalize::pregnancy_band_could_judge(
                        range.as_deref(),
                        basis.as_ref(),
                        sex.as_deref(),
                    );
                unjudged.then(|| {
                    // without sensitive read, no flag at all, as on every other read
                    let sent = ownhealth_normalize::unjudged_flag(basis.as_ref(), printed_flag.as_deref())
                        .filter(|_| sensitive);
                    let unjudged = Unjudged {
                        basis,
                        sent,
                        import_ref,
                        loinc,
                    };
                    (id, unjudged)
                })
            },
        )
        .collect())
}

/// [`export_profile`], holding only what `reach` allows.
pub async fn export_profile_for<W: Write + Seek>(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    profile_id: Uuid,
    out: W,
    fmt: &str,
    reach: ExportReach,
) -> Result<Value> {
    let wearables_access = reach.wearables;
    if fmt != "zip" {
        return Err(Error::Invalid(format!("unknown export format {fmt}")));
    }
    type ProfileRow = (
        Uuid,
        Uuid,
        String,
        String,
        Option<NaiveDate>,
        Option<String>,
        bool,
        Option<String>,
    );
    let prof: Option<ProfileRow> = sqlx::query_as(
        "select id, household_id, slug, display_name, birth_date, sex_at_birth, deceased, country from profile where id = $1",
    )
    .bind(profile_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((pid, household, slug, display_name, birth, sex, deceased, country)) = prof else {
        return Err(Error::NotFound("profile not found".into()));
    };
    let majority = access::majority(&mut *conn, household).await?;
    let (genome_dataset, genome_document): (bool, bool) = sqlx::query_as(AssertSqlSafe(format!(
        "select exists (select 1 from genome_dataset where profile_id = $1),
                exists (select 1 from document d where d.profile_id = $1 and {} = 'read:genome')",
        ownhealth_core::documents::scope_sql()
    )))
    .bind(profile_id)
    .fetch_one(&mut *conn)
    .await?;
    // Every manager sees the datasets. A genome file nothing was read from is known only to a caller
    // whose grant could open it, so for another caller neither the manifest nor a count changes with it.
    let known_genome = genome_dataset || (genome_document && reach.genome_files_granted);
    let reach = reach.for_person(
        access::is_minor(birth, access::today(), majority),
        known_genome,
        genome_dataset || genome_document,
    );
    let mut hidden = ProfileIds::hidden(&mut *conn, profile_id, reach.cycle).await?;
    // A document the reach does not open, by the file route's own rule: the file and every line
    // naming it stay out.
    let classified: Vec<(Uuid, Option<String>, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select d.id, d.doc_type, {} from document d where d.profile_id = $1",
        ownhealth_core::documents::CGM_SQL
    )))
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut hidden_docs: HashSet<Uuid> = HashSet::new();
    for (id, doc_type, cgm) in classified {
        let doc_hidden = !reach.opens(ownhealth_core::documents::scope_for(doc_type.as_deref(), cgm));
        let cgm_cycle_hidden = !reach.cycle_cgm && cgm;
        if doc_hidden {
            hidden.hide(id.to_string());
        }
        if doc_hidden || cgm_cycle_hidden {
            hidden_docs.insert(id);
        }
    }
    // Cycle records backed by a hidden document (e.g. a CGM-gated cycle CSV when the caller lacks
    // `read:wearables`) stay out of the archive along with their provenance and corrections.
    if reach.cycle && !hidden_docs.is_empty() {
        let doc_ids: Vec<Uuid> = hidden_docs.iter().copied().collect();
        let live = ownhealth_core::cycle_history::live_link_sql("l");
        let hidden_cycle_ids: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "with recursive hidden_src(id) as (
                 select id from src where profile_id = $1 and document_id = any($2)
             ),
             hidden_entries(id, src_id) as (
                 select e.id, e.src_id from cycle_entry e
                 where e.profile_id = $1 and (
                     e.src_id in (select id from hidden_src)
                     or exists (
                         select 1 from cycle_source_link l
                         where l.profile_id = $1 and l.entry_id = e.id
                           and l.src_id in (select id from hidden_src) and {live}
                     )
                 )
                 union
                 select e.id, e.src_id from cycle_entry e
                 join hidden_entries h on e.supersedes = h.id
                 where e.profile_id = $1
             ),
             hidden_intervals(id, src_id) as (
                 select i.id, i.src_id from cycle_interval i
                 where i.profile_id = $1 and (
                     i.src_id in (select id from hidden_src)
                     or exists (
                         select 1 from cycle_source_link l
                         where l.profile_id = $1 and l.interval_id = i.id
                           and l.src_id in (select id from hidden_src) and {live}
                     )
                 )
                 union
                 select i.id, i.src_id from cycle_interval i
                 join hidden_intervals h on i.supersedes = h.id
                 where i.profile_id = $1
             )
             select id::text from hidden_entries
             union select id::text from hidden_intervals
             union select id from hidden_src
             union select src_id from hidden_entries
             union select src_id from hidden_intervals"
        )))
        .bind(profile_id)
        .bind(&doc_ids)
        .fetch_all(&mut *conn)
        .await?;
        for id in hidden_cycle_ids {
            hidden.hide(id);
        }
    }
    // A daily CSV whose metadata (`source_id`, `method_key`, `method_version`, `providers`,
    // `timezone`) names a hidden id (e.g. a hidden cycle record) must be hidden before its
    // DocumentReference is written or its blob is copied into the ZIP.
    let daily_sources: Vec<(Uuid, String, String, String, Vec<String>, String)> = sqlx::query_as(
        "select d.document_id, s.external_id, d.method_key, d.method_version, d.providers, d.timezone
         from wearable_derivation d join wearable_source s on s.id = d.source_id
         where d.profile_id = $1",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    for (doc_id, external_id, method_key, method_version, providers, timezone) in daily_sources {
        if hidden.names(&json!([external_id, method_key, method_version, providers, timezone])) {
            hidden.hide(doc_id.to_string());
        }
    }
    let caller = Caller {
        profile: profile_id,
        sex_at_birth: sex.as_deref(),
        reach,
    };
    let items = Items::load(&mut *conn, &caller).await?;
    let withheld = Withheld::load(&mut *conn, profile_id, reach, &items, &mut hidden).await?;
    let mut w = Writer::new(out, hidden.clone());
    // A hidden standalone id in the profile's display name redacts only that field rather than
    // dropping the whole Patient resource; the manifest uses the same redacted display name.
    let display_name = if hidden.names(&Value::String(display_name.clone())) {
        "[redacted]".to_string()
    } else {
        display_name
    };
    let mut patient = Map::new();
    patient.insert("resourceType".into(), json!("Patient"));
    patient.insert("id".into(), json!(pid.to_string()));
    patient.insert("name".into(), json!([{"text": display_name}]));
    if let Some(b) = birth {
        patient.insert("birthDate".into(), json!(py_date(&b)));
    }
    if let Some(g) = sex.as_deref().filter(|s| ["female", "male", "unknown"].contains(s)) {
        patient.insert("gender".into(), json!(g));
    }
    if deceased {
        patient.insert("deceasedBoolean".into(), json!(true));
    }
    if let Some(c) = country.as_deref().filter(|c| !c.is_empty()) {
        patient.insert("address".into(), json!([{"country": c}]));
    }
    w.line("fhir/Patient.ndjson", &Value::Object(patient))?;
    let patient_ref = json!({"reference": format!("Patient/{pid}")});
    let (fhir_tables, raw_tables) = tables(conn).await?;
    let mut cites: HashMap<String, Vec<String>> = HashMap::new();
    let mut by_fact = HashMap::new();
    let mut counts = Map::new();
    type FhirRow = (
        String,
        Option<Value>,
        Option<String>,
        Option<String>,
        Option<Json<Vec<FamilyCondition>>>,
        Option<Uuid>,
        Option<Value>,
        Option<Value>,
    );
    // a FHIR panel is stored on each of its component rows, with only that row's own part judged:
    // each row is exported with only its own part (`component<n>`, or "" for the panel's own value),
    // so no part is exported twice with two judgments. The resource as sent stays in `source_fhir`.
    // Map `src_id -> (base_ref, document_id, part)` so rows belonging to the same imported panel
    // document group cleanly without colliding across repeated imports, re-pulls, or retractions.
    let parts: HashMap<String, (String, Option<Uuid>, String)> = sqlx::query_as::<_, (String, String, Option<Uuid>)>(
        "select distinct s.id::text, s.import_ref, s.document_id from observation o join src s on s.id = o.src_id \
             where o.profile_id = $1 and s.kind = 'fhir_import' and s.import_ref is not null",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|(src, import_ref, document_id)| {
        let (base, part) = match import_ref.rsplit_once('#') {
            Some((b, p)) => (b.to_string(), p.to_string()),
            None => (import_ref, String::new()),
        };
        (src, (base, document_id, part))
    })
    .collect();
    let unjudged = unjudged_in_pregnancy(&mut *conn, profile_id, reach).await?;
    for table in &fhir_tables {
        let log_kind = health_log::kind_for_table(table);
        let q = if let Some(spec) = log_kind {
            // Render every version from its columns. The raw file also keeps the received FHIR.
            let mut row = spec.row_sql("t");
            // Replace only the FHIR projection's link. The raw row pins the local version.
            if spec == health_log::kinds::DOSE_EVENT {
                row.push_str(
                    " || jsonb_build_object('course_id', (select coalesce(m.fhir->>'id', m.id::text)
                    from medication_statement m where m.id = t.course_id and m.profile_id = t.profile_id))",
                );
            }
            format!(
                "select id::text, {row}, status, src_id, null::jsonb, null::uuid, null::jsonb, null::jsonb from {} t where profile_id = $1 order by id",
                quote(table)
            )
        } else if table == family::TABLE {
            // An edited review item generates a fresh snapshot while keeping the import provenance.
            // Compare against the received FHIR to preserve untouched imports, including those accepted in review.
            "select m.id::text, m.fhir, m.status, m.src_id,
             case when s.kind <> 'fhir_import' or ( \
               m.accepted_by = 'person' and exists ( \
                 select 1 from review_item ri where ri.document_id = s.document_id and ri.profile_id = m.profile_id \
                 and ri.kind = 'fhir_unmapped' and ri.payload->>'projection' = 'family_member' \
                 and m.id = any(ri.result_ids) and ri.payload #> '{member,fhir}' is distinct from m.fhir \
               ) \
             ) then m.conditions end, m.ancestor_id, null::jsonb,
             jsonb_build_object('sensitivity', m.sensitivity)
             from family_member m join src s on s.id = m.src_id
             left join family_ancestor a on a.id = m.ancestor_id and a.household_id = (select household_id from profile where id = $1)
             where m.profile_id = $1 and (m.ancestor_id is null or (a.id is not null and m.status = 'current'
               and exists (select 1 from family_link_visible v where v.member_id = m.id))) order by m.id"
                .to_string()
        } else {
            let cols = columns(conn, table).await?;
            let status = if cols.contains("status") {
                "status::text"
            } else {
                "null::text"
            };
            let src = if cols.contains("src_id") {
                "src_id::text"
            } else {
                "null::text"
            };
            let local = if table == "medication_statement" {
                "jsonb_build_object('sensitivity', sensitivity, 'kind', kind, 'name', name, \
                 'strength', strength, 'ingredient', ingredient)"
            } else if cols.contains("sensitivity") {
                "jsonb_build_object('sensitivity', sensitivity)"
            } else {
                "null::jsonb"
            };
            format!(
                "select id::text, fhir, {status}, {src}, null::jsonb, null::uuid, null::jsonb, {local} \
                 from {} where profile_id = $1 order by id",
                quote(table)
            )
        };
        // A shared relative's facts and citation come from its resolved inputs.
        let shared: HashMap<String, (Value, Option<String>)> = if table == family::TABLE {
            family::gate::whole_profile(&mut *conn, profile_id)
                .await?
                .into_iter()
                .filter(|m| m.ancestor_id.is_some())
                .map(|m| {
                    let facts = family::shared_member_in(&m);
                    let mut fhir = family::fhir(&facts)?;
                    // a relative sensitive only through its files has no category label to carry:
                    // the generic restriction keeps it closed after a restore (#305 review round 4)
                    if m.is_sensitive() && m.sensitivity.is_empty() {
                        family::mark_restricted(&mut fhir);
                    }
                    Ok((m.id.to_string(), (fhir, m.citation().map(str::to_string))))
                })
                .collect::<Result<_>>()?
        } else {
            HashMap::new()
        };
        let mut rows = sqlx::query_as::<_, FhirRow>(AssertSqlSafe(q))
            .bind(profile_id)
            .fetch(&mut *conn);
        struct SplitPanelRoot {
            res: Map<String, Value>,
            status: Option<String>,
            cite_ref: Option<(String, String)>,
            id: String,
        }
        struct SplitPanel {
            orig_id: Option<String>,
            min_src_id: String,
            shell: Map<String, Value>,
            roots: Vec<SplitPanelRoot>,
            component_refs: Vec<(String, String, Option<String>)>,
        }
        let mut split_panels: BTreeMap<(String, Option<Uuid>), SplitPanel> = BTreeMap::new();
        while let Some((id, fhir, status, src_id, family_conditions, ancestor, _, row_columns)) =
            rows.try_next().await?
        {
            if withheld.row(&id) {
                continue;
            }
            let (fhir, src_id) = match ancestor.and(shared.get(&id)) {
                Some((value, citation)) => (Some(value.clone()), citation.clone()),
                None if ancestor.is_some() => continue,
                None => match (log_kind, fhir) {
                    (Some(spec), Some(Value::Object(row))) => (
                        Some(health_log::fhir_resource(spec, &health_log::stored_fields(spec, row))),
                        src_id,
                    ),
                    (_, fhir) => (fhir, src_id),
                },
            };
            let mut fhir = fhir;
            if table == "observation"
                && let Some(resource) = fhir.as_mut()
                && let Some(u) = unjudged.get(&id)
            {
                ownhealth_normalize::unjudge_fhir(
                    resource,
                    u.basis.as_ref(),
                    u.sent.as_deref(),
                    u.import_ref.as_deref(),
                    u.loinc.as_deref(),
                );
            }
            if let Some(resource) = fhir.as_mut() {
                withheld.unreference(resource);
                withheld.forget_documents(resource, true, true);
            }
            let mut res = match fhir {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            };
            let mut split_panel = false;
            let mut split_panel_root_key: Option<(String, Option<Uuid>)> = None;
            let mut split_panel_component_key: Option<((String, Option<Uuid>), String)> = None;
            if table == "observation"
                && let Some(src_key) = src_id.as_ref()
                && let Some((base_ref, document_id, part)) = parts.get(src_key)
            {
                let has_root_value = res.keys().any(|k| k.starts_with("value"));
                let before_components = res
                    .get("component")
                    .and_then(Value::as_array)
                    .map(|cs| {
                        cs.iter()
                            .filter(|c| c.as_object().is_some_and(|o| o.keys().any(|k| k.starts_with("value"))))
                            .count()
                    })
                    .unwrap_or(0);
                let before_parts = usize::from(has_root_value) + before_components;
                if before_parts > 1 {
                    split_panel = true;
                    let orig_id = res.get("id").and_then(Value::as_str).map(str::to_string);
                    let panel_key = (base_ref.clone(), *document_id);
                    let entry = split_panels.entry(panel_key.clone()).or_insert_with(|| {
                        let mut shell = res.clone();
                        shell.insert("resourceType".into(), json!("Observation"));
                        shell.shift_remove("component");
                        shell.shift_remove("referenceRange");
                        shell.shift_remove("interpretation");
                        shell.shift_remove("dataAbsentReason");
                        shell.retain(|k, _| !k.starts_with("value"));
                        if !shell.contains_key("subject") {
                            shell.insert("subject".into(), patient_ref.clone());
                        }
                        SplitPanel {
                            orig_id: orig_id.clone(),
                            min_src_id: src_key.clone(),
                            shell,
                            roots: Vec::new(),
                            component_refs: Vec::new(),
                        }
                    });
                    if src_key < &entry.min_src_id {
                        entry.min_src_id.clone_from(src_key);
                    }
                    if part.is_empty() {
                        split_panel_root_key = Some(panel_key);
                    } else {
                        split_panel_component_key = Some((panel_key, part.clone()));
                    }
                }
                crate::ips::only_shown(&mut res, std::slice::from_ref(part));
            }
            if let Some(Json(conditions)) = family_conditions
                && ancestor.is_none()
                && !conditions.is_empty()
            {
                res.insert("condition".into(), json!(family::fhir_conditions(&conditions)?));
            }
            let rtype = res
                .get("resourceType")
                .and_then(Value::as_str)
                .filter(|s| safe_resource_type(s))
                .unwrap_or("Basic")
                .to_string();
            res.insert("resourceType".into(), json!(rtype));
            if split_panel || !res.contains_key("id") {
                res.insert("id".into(), json!(id));
            }
            // the typed columns the resource does not say (privacy labels, a medicine's own fields),
            // written the way the import reads them back
            if let Some(Value::Object(row_columns)) = &row_columns {
                ownhealth_core::fhir::local::annotate(table, row_columns, &mut res);
            }
            let mut meta = match res.get("meta") {
                Some(Value::Object(m)) => m.clone(),
                _ => Map::new(),
            };
            if let Some(s) = status.as_deref().filter(|s| !s.is_empty()) {
                let mut tags = match meta.get("tag") {
                    Some(Value::Array(a)) => a.clone(),
                    _ => Vec::new(),
                };
                tags.push(json!({"system": LIFECYCLE_TAG, "code": s}));
                meta.insert("tag".into(), Value::Array(tags));
            }
            if table == family::TABLE
                && let Some(Value::Array(tags)) = meta.get_mut("tag")
            {
                const MEMBER_ID: &str = "urn:ownhealth:family-member-id";
                tags.retain(|tag| tag["system"] != MEMBER_ID && tag["system"] != family::ancestors::FHIR_TAG);
                if let Some(id) = ancestor {
                    tags.push(json!({"system": family::ancestors::FHIR_TAG, "code": id}));
                }
                if res["id"].as_str() != Some(id.as_str()) {
                    tags.push(json!({"system": MEMBER_ID, "code": id}));
                }
            }
            let mut cite_ref = None;
            if let Some(s) = src_id.filter(|s| !s.is_empty()) {
                meta.insert("source".into(), json!(format!("urn:ownhealth:src:{s}")));
                let rid = match &res["id"] {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                cite_ref = Some((s, format!("{rtype}/{rid}")));
            }
            res.insert("meta".into(), Value::Object(meta));
            // a relative is the exported profile's: it names the Patient above, never the Patient
            // of the file it came from, which the export does not carry (#305 review round 3,
            // finding 3)
            if table == family::TABLE {
                res.insert("patient".into(), patient_ref.clone());
            }
            if !res.contains_key("subject") && !res.contains_key("patient") {
                let field = if PATIENT_FIELD.contains(&rtype.as_str()) {
                    "patient"
                } else {
                    "subject"
                };
                res.insert(field.into(), patient_ref.clone());
            }
            if let Some(root_key) = split_panel_root_key
                && let Some(panel) = split_panels.get_mut(&root_key)
            {
                panel.roots.push(SplitPanelRoot {
                    res,
                    status,
                    cite_ref,
                    id: id.clone(),
                });
            } else if w.line(&format!("fhir/{rtype}.ndjson"), &Value::Object(res))? {
                if let Some((comp_key, comp_part)) = split_panel_component_key
                    && let Some(panel) = split_panels.get_mut(&comp_key)
                {
                    panel
                        .component_refs
                        .push((comp_part, format!("Observation/{id}"), status.clone()));
                }
                if let Some((s, reference)) = cite_ref {
                    by_fact.insert((table.clone(), id.clone()), reference.clone());
                    cites.entry(s).or_default().push(reference);
                }
                bump(&mut counts, &rtype, 1);
            }
        }
        // Finalize split panels:
        // - If the root row has its own value, attach `hasMember` to the root row (under its own
        //   observation UUID) pointing at the split component UUIDs matching its version (never
        //   retracted) — no extra resource.
        // - If the root has no value (a pure panel), emit one wrapper Observation with `hasMember`
        //   to the active component UUIDs, using a deterministic UUID v5 derived from `(src_id, orig_id)`
        //   and carrying the original FHIR id in `identifier` (`urn:ownhealth:fhir-id`).
        for (_, mut panel) in split_panels {
            let active_components: Vec<(String, String, Option<String>)> = panel
                .component_refs
                .into_iter()
                .filter(|(_, _, s)| s.as_deref() != Some("retracted"))
                .collect();
            if !panel.roots.is_empty() {
                for mut root in panel.roots {
                    let members = panel_members_for_status(&active_components, root.status.as_deref());
                    merge_has_member(&mut root.res, members);
                    if w.line("fhir/Observation.ndjson", &Value::Object(root.res))? {
                        if let Some((s, reference)) = root.cite_ref {
                            by_fact.insert((table.clone(), root.id), reference.clone());
                            cites.entry(s).or_default().push(reference);
                        }
                        bump(&mut counts, "Observation", 1);
                    }
                }
            } else {
                let has_current = active_components
                    .iter()
                    .any(|(_, _, s)| s.as_deref() == Some("current"));
                let members: Vec<Value> = active_components
                    .into_iter()
                    .filter(|(_, _, s)| !has_current || s.as_deref() == Some("current"))
                    .map(|(_, r, _)| json!({"reference": r}))
                    .collect();
                if !members.is_empty() {
                    let orig = panel.orig_id.as_deref().unwrap_or("");
                    let wrapper_id = panel_wrapper_id(&panel.min_src_id, orig);
                    panel.shell.insert("id".into(), json!(wrapper_id));
                    if let Some(orig_id) = panel.orig_id.filter(|s| !s.is_empty()) {
                        let mut ids = match panel.shell.get("identifier") {
                            Some(Value::Array(a)) => a.clone(),
                            _ => Vec::new(),
                        };
                        ids.push(json!({"system": "urn:ownhealth:fhir-id", "value": orig_id}));
                        panel.shell.insert("identifier".into(), Value::Array(ids));
                    }
                    merge_has_member(&mut panel.shell, members);
                    if w.line("fhir/Observation.ndjson", &Value::Object(panel.shell))? {
                        bump(&mut counts, "Observation", 1);
                    }
                }
            }
        }
    }

    // documents and their files; a file the blob store lacks is listed in the manifest, never dropped quietly
    let mut missing = Vec::new();
    w.touch("fhir/DocumentReference.ndjson");
    type DocRow = (
        Uuid,
        Vec<u8>,
        Option<String>,
        String,
        i64,
        Option<String>,
        String,
        Option<DateTime<Utc>>,
        DateTime<Utc>,
    );
    let sensitive = ownhealth_core::documents::sensitive_document_sql("d.id");
    let docs: Vec<DocRow> = sqlx::query_as(AssertSqlSafe(format!(
        "select id, blob_sha256, filename, mime, size_bytes, doc_type, status, collected_at, created_at
         from document d where profile_id = $1 and not exists (
             select 1 from wearable_derivation w where w.document_id = d.id and
             (not $2 or (not $3 and (w.sensitive or {sensitive}))))
         order by created_at, id"
    )))
    .bind(profile_id)
    .bind(wearables_access.0)
    .bind(wearables_access.1)
    .fetch_all(&mut *conn)
    .await?;
    // the original of a cycle CSV import, without the cycle reach: neither its entry nor its file
    let docs: Vec<DocRow> = docs
        .into_iter()
        .filter(|d| !hidden.contains(&d.0.to_string()) && !withheld.document(d.0))
        .collect();
    let mut written_docs: HashSet<Uuid> = HashSet::new();
    for (id, sha, filename, mime, size, doc_type, status, collected, created) in &docs {
        let sha = hex::encode(sha);
        let filename = filename.as_ref().filter(|name| !withheld.names_document(name));
        let path = format!("files/{sha}/{}", safe_name(filename.map(String::as_str)));
        let doc = json!({
            "resourceType": "DocumentReference",
            "id": id.to_string(),
            "status": if status == "active" { "current" } else { "entered-in-error" },
            "type": {"text": doc_type.as_deref().unwrap_or("other")},
            "subject": patient_ref,
            "date": py_isoformat_utc(&collected.unwrap_or(*created)),
            "content": [{"attachment": {"contentType": mime, "url": path, "title": filename, "size": size}}],
        });
        // A line the writer left out (its file name names a hidden id) takes its file and its count
        // with it: no file without its entry.
        if !w.line("fhir/DocumentReference.ndjson", &doc)? {
            continue;
        }
        written_docs.insert(*id);
        if !blocking(|| w.blob(&path, blobs, BlobOwner::Profile(profile_id), &sha))? {
            missing.push(json!({"path": path, "source_blob": sha}));
        }
    }
    let shared_docs = sqlx::query(
        "select d.*, m.member_id from family_ancestor_document d
         join family_link_visible m on m.ancestor_id = d.ancestor_id
         join family_ancestor a on a.id = m.ancestor_id
         join profile p on p.id = m.profile_id and p.household_id = a.household_id
         where m.profile_id = $1 and d.revoked_at is null order by d.created_at, d.id",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    let shared_links = "ownhealth/family_ancestor_document.ndjson";
    w.touch(shared_links);
    let mut written_shared: HashSet<Uuid> = HashSet::new();
    let mut shared_link_lines = 0usize;
    for row in &shared_docs {
        if !reach.sensitive_records && row.try_get::<bool, _>("sensitivity")? {
            continue;
        }
        let id: Uuid = row.try_get("id")?;
        let ancestor: Uuid = row.try_get("ancestor_id")?;
        let member: Uuid = row.try_get("member_id")?;
        let sha = hex::encode(row.try_get::<Vec<u8>, _>("blob_sha256")?);
        let filename: Option<String> = row.try_get("filename")?;
        let path = format!("files/{sha}/{}", safe_name(filename.as_deref()));
        let written = w.line(
            "fhir/DocumentReference.ndjson",
            &json!({
                "resourceType": "DocumentReference",
                "id": id,
                "status": "current",
                "context": {"related": [{"reference": format!("FamilyMemberHistory/{member}")}]},
                "content": [{"attachment": {
                    "contentType": row.try_get::<String, _>("mime")?, "url": path,
                    "title": filename, "size": row.try_get::<i64, _>("size_bytes")?,
                }}],
            }),
        )?;
        if !written {
            continue;
        }
        written_shared.insert(id);
        if w.line(
            shared_links,
            &json!({"ancestor_id": ancestor, "family_member_id": member, "document_id": id}),
        )? {
            shared_link_lines += 1;
        }
        if !blocking(|| w.blob(&path, blobs, BlobOwner::Pending(id), &sha))? {
            missing.push(json!({"path": path, "source_blob": sha}));
        }
    }
    counts.insert(
        "DocumentReference".into(),
        json!(written_docs.len() + written_shared.len()),
    );
    counts.insert("ownhealth/family_ancestor_document".into(), json!(shared_link_lines));
    let exported_docs: HashSet<Uuid> = written_docs;
    // A family proposal can name shared evidence as well as the profile's own documents.
    let mut exported_evidence = exported_docs.clone();
    exported_evidence.extend(written_shared.iter().copied());

    // A daily CSV's citations go only with its document: active, written to the ZIP, and readable
    // with the caller's wearable scopes. The same rule filters the raw `src` rows below.
    let allowed_daily_docs: Vec<Uuid> = docs
        .iter()
        .filter(|doc| doc.6 == "active" && exported_docs.contains(&doc.0))
        .map(|doc| doc.0)
        .collect();
    let hidden_daily_src = |import_ref: Option<&str>, document: Option<Uuid>| {
        import_ref.is_some_and(|reference| reference.starts_with("csv:line:"))
            && !document.is_some_and(|id| allowed_daily_docs.contains(&id))
    };

    // The protected export includes the native link and the matching FHIR Provenance target.
    let links: Vec<(String, String, String)> = sqlx::query_as(
        "select c.src_id, c.record_kind, c.record_id::text from corroborated_fact c
         join src s on s.id = c.src_id where c.profile_id = $1 and s.profile_id = $1 order by c.src_id",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    for (src, kind, id) in links {
        if let Some(target) = by_fact.get(&(kind, id)) {
            cites.entry(src).or_default().push(target.clone());
        }
    }
    let observation_links: Vec<Value> = sqlx::query_scalar(
        "select to_jsonb(l) from observation_link l join observation o on o.id = l.observation_id
         join src s on s.id = l.src_id left join document d on d.id = l.document_id
         where o.profile_id = $1 and s.profile_id = $1 and (l.document_id is null or d.profile_id = $1)
         order by l.observation_id, l.src_id",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    if !observation_links.is_empty() {
        let mut written = 0u64;
        for link in observation_links {
            if names_unexported(&link, &exported_docs) {
                continue;
            }
            if w.line("ownhealth/observation_link.ndjson", &link)? {
                written += 1;
            }
        }
        if written > 0 {
            bump(&mut counts, "ownhealth/observation_link", written);
        }
    }
    // provenance: one per src id of the profile
    w.touch("fhir/Provenance.ndjson");
    {
        let mut rows = sqlx::query(
            "select id, kind, actor_kind, document_id, page_no, bbox, import_ref, created_at from src \
             where profile_id = $1 order by id",
        )
        .bind(profile_id)
        .fetch(&mut *conn);
        while let Some(s) = rows.try_next().await? {
            let id: String = s.try_get("id")?;
            if hidden.contains(&id) {
                continue;
            }
            let kind: String = s.try_get("kind")?;
            let actor_kind: String = s.try_get("actor_kind")?;
            let document_id: Option<Uuid> = s.try_get("document_id")?;
            let page_no: Option<i32> = s.try_get("page_no")?;
            let bbox: Option<Vec<f32>> = s.try_get("bbox")?;
            let import_ref: Option<String> = s.try_get("import_ref")?;
            if hidden_daily_src(import_ref.as_deref(), document_id) {
                continue;
            }
            let created_at: DateTime<Utc> = s.try_get("created_at")?;
            let targets: Vec<Value> = match cites.get(&id) {
                Some(refs) if !refs.is_empty() => refs.iter().map(|r| json!({"reference": r})).collect(),
                _ => vec![patient_ref.clone()],
            };
            let mut entry = Map::new();
            entry.insert("resourceType".into(), json!("Provenance"));
            entry.insert("id".into(), json!(id.replace('_', "-")));
            entry.insert("target".into(), Value::Array(targets));
            entry.insert("recorded".into(), json!(py_isoformat_utc(&created_at)));
            entry.insert(
                "agent".into(),
                json!([{"type": {"text": actor_kind}, "who": {"display": kind}}]),
            );
            let mut ext = vec![json!({"url": "urn:ownhealth:src", "valueString": id})];
            let mut entity = None;
            if let Some(doc) = document_id.filter(|d| exported_docs.contains(d)) {
                entity = Some(json!([{"role": "source", "what": {"reference": format!("DocumentReference/{doc}")}}]));
                ext.push(
                    json!({"url": "urn:ownhealth:location", "valueString": location(doc, page_no, bbox.as_deref())}),
                );
            }
            if let Some(r) = import_ref
                .filter(|r| !r.is_empty() && !withheld.names_document(r) && !withheld.names_digest(r, document_id))
            {
                ext.push(json!({"url": "urn:ownhealth:import-ref", "valueString": r}));
            }
            // Python's key order: "extension" is in the literal, "entity" is added after it
            entry.insert("extension".into(), Value::Array(ext));
            if let Some(e) = entity {
                entry.insert("entity".into(), e);
            }
            if w.line("fhir/Provenance.ndjson", &Value::Object(entry))? {
                bump(&mut counts, "Provenance", 1);
            }
        }
    }

    // genome files: each holds every finding, the sensitive ones too
    let genome: Vec<(Uuid, Vec<Option<String>>)> = sqlx::query_as(
        "select id, array[encode(facts_blob, 'hex'), encode(vcf_blob, 'hex'), encode(tbi_blob, 'hex'), \
         encode(coverage_blob, 'hex')] from genome_dataset where profile_id = $1 order by id",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    for (gid, shas) in genome.into_iter().filter(|_| reach.genome_files) {
        for ((_, name), sha) in GENOME_FILES.iter().zip(shas) {
            if let Some(sha) = sha {
                let path = format!("genome/{gid}/{name}");
                if !blocking(|| w.blob(&path, blobs, BlobOwner::Profile(profile_id), &sha))? {
                    missing.push(json!({"path": path, "source_blob": sha}));
                }
            }
        }
    }

    let daily_sources = export_daily(conn, &mut w, &mut counts, pid, &patient_ref, &allowed_daily_docs).await?;
    // the log names what was read at the time: an event that nobody of this age can open has no id there
    let gone = events_not_read_of_age(conn, &[profile_id]).await?;
    // everything else, as stored
    for table in &raw_tables {
        // Without the cycle reach the archive does not even name the cycle tables.
        if !reach.cycle && CYCLE_TABLES.contains(&table.as_str()) {
            continue;
        }
        if withheld.table(table) {
            continue;
        }
        let path = format!("ownhealth/{table}.ndjson");
        if table != "archive_record_source" {
            w.touch(&path);
        }
        // ... nor keep an audit row that traces the cycle history: the log is read as every reader
        // of it reads it.
        let from = if table == "audit_event" && !reach.cycle {
            ownhealth_core::cycle_reach::audit_rows_sql("t", "array[]::uuid[]")
        } else if table == "genome_event" {
            // a change that reads in two ways: only the one of the person's age now, as in the app
            let other = ownhealth_genome::clinvar::other_reader_sql("e", reach.minor);
            format!("(select e.* from genome_event e where not {other}) t")
        } else {
            format!("{} t", quote(table))
        };
        // `t.*`, not `t`: in a table with a column named t (wearable_sample, wearable_rollup,
        // vendor_score), `to_jsonb(t)` reads that column and each line would be a bare timestamp
        let row = health_log::kind_for_table(table).map_or_else(|| "to_jsonb(t.*)".into(), |spec| spec.row_sql("t"));
        let q = format!("select {row} from {from} where t.profile_id = $1");
        // `ask` is dropped with the reader at the end of this table, so the next one has JIT as before
        let mut ask;
        let reader: &mut PgConnection = if table == "genome_event" {
            ask = ownhealth_genome::withdrawal::without_jit(&mut *conn).await?;
            &mut ask
        } else {
            &mut *conn
        };
        let mut rows = sqlx::query_scalar::<_, Value>(AssertSqlSafe(q))
            .bind(profile_id)
            .fetch(reader);
        let mut n = 0u64;
        while let Some(row) = rows.try_next().await? {
            let row = if table == "review_item" {
                items.shown(row)
            } else {
                Some(row)
            };
            // before the ids go: they say what else the entry is about
            if reach.minor
                && table == "audit_event"
                && row.as_ref().is_some_and(|row| withheld.entry_names_other(row, &hidden))
            {
                continue;
            }
            let row = row.map(|row| {
                if reach.minor {
                    return shown_for_a_minor(table, row);
                }
                let mut row = row;
                if table == "audit_event" {
                    without_events(&mut row, &gone);
                }
                row
            });
            let Some(mut row) = row.and_then(|row| withheld.raw_row(table, row)) else {
                continue;
            };
            // a review item shows without the hidden ids its agent read, or not at all when it is
            // about hidden data itself; any other row that names a hidden id the writer leaves out
            if table == "review_item" {
                let Some(shown) = hidden.review_row(row) else {
                    continue;
                };
                row = shown;
                without_internal_fields(&mut row);
            }
            if table == "document"
                && !row["id"]
                    .as_str()
                    .and_then(|id| id.parse().ok())
                    .is_some_and(|id| exported_docs.contains(&id))
            {
                continue;
            }
            // an earlier document that is not in the archive, such as one that moved to another profile (#615)
            if table == "document" && !exported(&row["near_duplicate_of"], &exported_docs) {
                row["near_duplicate_of"] = Value::Null;
            }
            if table == "document" && !reach.import_breakdown {
                let mime = row["mime"].as_str().map(str::to_string);
                if let Some(flags) = row["flags"].as_object_mut() {
                    import_total::total_alone_in_flags(mime.as_deref(), flags);
                }
            }
            if table == "review_item"
                && row.pointer("/payload/draft/record_kind").and_then(Value::as_str)
                    == Some(ownhealth_core::derived_wearables::KIND)
                && (!wearables_access.0 || (row["payload"]["sensitive"] == true && !wearables_access.1))
            {
                continue;
            }
            if table == "wearable_source"
                && row["provider"] == "derived_csv"
                && !row["id"].as_i64().is_some_and(|id| daily_sources.contains(&id))
            {
                continue;
            }
            if table == "src"
                && hidden_daily_src(
                    row["import_ref"].as_str(),
                    row["document_id"].as_str().and_then(|id| id.parse().ok()),
                )
            {
                continue;
            }
            if table == "review_item"
                && row.pointer("/payload/draft/record_kind").and_then(Value::as_str)
                    == Some(ownhealth_core::derived_wearables::DAY_KIND)
                && !row["document_id"]
                    .as_str()
                    .and_then(|id| id.parse().ok())
                    .is_some_and(|id| allowed_daily_docs.contains(&id))
            {
                continue;
            }
            if table == "review_item"
                && let Some(obj) = row.as_object()
            {
                let doc_moved = obj
                    .get("document_id")
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .is_some_and(|doc_id| !exported_docs.contains(&doc_id));
                let ctx_moved = obj
                    .get("context_documents")
                    .and_then(Value::as_array)
                    .is_some_and(|docs| {
                        docs.iter()
                            .filter_map(Value::as_str)
                            .filter_map(|s| Uuid::parse_str(s).ok())
                            .any(|doc_id| !exported_docs.contains(&doc_id))
                    });
                let evidence_moved =
                    proposal_evidence(obj.get("payload")).any(|doc_id| !exported_evidence.contains(&doc_id));
                // it tells of its earlier document too, and the app shows it to nobody once that one has left (#615)
                let earlier_moved = obj.get("kind").and_then(Value::as_str) == Some("near_duplicate")
                    && !obj.get("ref_id").is_some_and(|id| exported(id, &exported_docs));
                if doc_moved || ctx_moved || evidence_moved || earlier_moved {
                    continue;
                }
            }
            if table == "src"
                && let Some(obj) = row.as_object_mut()
            {
                let detached = obj
                    .shift_remove("document_detached")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let moved = obj
                    .get("document_id")
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .is_some_and(|doc_id| !exported_docs.contains(&doc_id));
                if detached || moved {
                    obj.shift_remove("document_id");
                    obj.shift_remove("page_no");
                    obj.shift_remove("bbox");
                    obj.shift_remove("label");
                }
            }
            if w.line(&path, &row)? {
                n += 1;
            }
        }
        if n > 0 || table != "archive_record_source" {
            counts.insert(format!("ownhealth/{table}"), json!(n));
        }
    }
    // Linked rows without their own profile_id are reached through their parent record.
    for (table, query) in [
        (
            "medication_label",
            "select to_jsonb(l.*) from medication_label l join medication_statement m on m.id = l.medication_id \
             where m.profile_id = $1 order by l.medication_id, l.document_id",
        ),
        (
            "note_quote",
            "select to_jsonb(q.*) from note_quote q join note n on n.id = q.note_id \
             join document d on d.id = q.document_id \
             join src s on s.id = q.src_id and s.document_id = d.id \
             where n.profile_id = $1 and d.profile_id = $1 and s.profile_id = $1 and d.status = 'active' \
             order by q.note_id, q.position",
        ),
        (
            "note_source",
            "select to_jsonb(c.*) from note_source c join note n on n.id = c.note_id \
             join src s on s.id = c.src_id \
             where n.profile_id = $1 and s.profile_id = $1 \
             order by c.note_id, c.position",
        ),
    ] {
        let path = format!("ownhealth/{table}.ndjson");
        w.touch(&path);
        let mut rows = sqlx::query_scalar::<_, Value>(query).bind(profile_id).fetch(&mut *conn);
        let mut n = 0u64;
        while let Some(row) = rows.try_next().await? {
            if matches!(table, "medication_label" | "note_quote") && names_unexported(&row, &exported_docs) {
                continue;
            }
            if w.line(&path, &row)? {
                n += 1;
            }
        }
        counts.insert(format!("ownhealth/{table}"), json!(n));
    }
    // An attachment follows a relative's versions. A document moved to another profile is
    // outside this archive, just as it is outside the family document list.
    {
        let path = "ownhealth/family_member_document.ndjson";
        w.touch(path);
        let mut rows = sqlx::query_scalar::<_, Value>(
            "select to_jsonb(l.*) from family_member_document l
             join family_member m on m.id = l.family_member_id
             join document d on d.id = l.document_id and d.profile_id = m.profile_id
             where m.profile_id = $1 order by l.family_member_id, l.document_id",
        )
        .bind(profile_id)
        .fetch(&mut *conn);
        let mut n = 0u64;
        while let Some(row) = rows.try_next().await? {
            // a link to a file the archive left out would point at nothing
            if names_unexported(&row, &exported_docs) {
                continue;
            }
            if w.line(path, &row)? {
                n += 1;
            }
        }
        counts.insert("ownhealth/family_member_document".into(), json!(n));
    }
    blocking(|| w.close_lines())?;
    let versions: Vec<i32> = sqlx::query_scalar("select version from schema_migrations order by version")
        .fetch_all(&mut *conn)
        .await?;
    let mut manifest = json!({
        "format": FORMAT,
        "generated_at": py_isoformat_utc(&Utc::now()),
        "ownhealth_version": env!("CARGO_PKG_VERSION"),
        "schema_migrations": versions,
        "fhir_version": "4.0.1",
        "profile": {"id": pid.to_string(), "slug": slug, "display_name": display_name},
        "counts": counts,
        "files": w.files,
        "missing_blobs": missing,
    });
    if reach.minor {
        // the same line for every minor, so it says nothing about what this one carries
        manifest["left_out"] = json!([MINOR_GENOME]);
    } else if !reach.genome_switch && known_genome {
        // the switch decides this line, never a finding
        manifest["left_out"] = json!([GENOME_SWITCH_OFF]);
    }
    blocking(|| w.finish(&manifest))?;
    Ok(manifest)
}

async fn export_daily<W: Write + Seek>(
    conn: &mut PgConnection,
    w: &mut Writer<W>,
    counts: &mut Map<String, Value>,
    profile: Uuid,
    patient_ref: &Value,
    documents: &[Uuid],
) -> Result<HashSet<i64>> {
    let mut sources = HashSet::new();
    let mut rejected_sources = HashSet::new();
    let methods: Vec<Value> = sqlx::query_scalar(
        "select to_jsonb(d.*) || jsonb_build_object('source', s.external_id)
         from wearable_derivation d join wearable_source s on s.id = d.source_id
         where d.profile_id = $1 and d.document_id = any($2) order by d.id",
    )
    .bind(profile)
    .bind(documents)
    .fetch_all(&mut *conn)
    .await?;
    if methods.is_empty() {
        return Ok(sources);
    }
    for method in methods {
        if !w.line("ownhealth/wearable_derivation.ndjson", &method)? {
            continue;
        }
        bump(counts, "ownhealth/wearable_derivation", 1);
        let source = method["source_id"].as_i64().unwrap_or_default();
        let device = format!("wearable-source-{source}");
        if rejected_sources.contains(&source) {
            continue;
        }
        if !sources.contains(&source) {
            if !w.line(
                "fhir/Device.ndjson",
                &json!({
                    "resourceType": "Device", "id": device, "identifier": [{"value": method["source"]}]
                }),
            )? {
                rejected_sources.insert(source);
                continue;
            }
            sources.insert(source);
            bump(counts, "Device", 1);
        }
        let id: Uuid = serde_json::from_value(method["id"].clone())?;
        let document = format!(
            "DocumentReference/{}",
            method["document_id"].as_str().unwrap_or_default()
        );
        let mut rows = sqlx::query_scalar::<_, Value>(
            "select to_jsonb(d.*) from wearable_derived_day d where derivation_id = $1
             order by local_date, metric, statistic, recorded_at, id",
        )
        .bind(id)
        .fetch(&mut *conn);
        while let Some(row) = rows.try_next().await? {
            if !w.line("ownhealth/wearable_derived_day.ndjson", &row)? {
                continue;
            }
            bump(counts, "ownhealth/wearable_derived_day", 1);
            if row["status"] != "current" {
                continue;
            }
            write_daily_fhir(w, counts, patient_ref, &method, &row, &device, &document)?;
        }
    }
    Ok(sources)
}

fn write_daily_fhir<W: Write + Seek>(
    w: &mut Writer<W>,
    counts: &mut Map<String, Value>,
    patient_ref: &Value,
    method: &Value,
    row: &Value,
    device: &str,
    document: &str,
) -> Result<()> {
    let id = row["id"].as_str().unwrap_or_default();
    let unit = row["unit"].as_str().unwrap_or_default();
    let code = match unit {
        "bpm" => "/min",
        "count" => "{steps}",
        _ => unit,
    };
    let mut obs = json!({
        "resourceType": "Observation", "id": id, "status": if row["quality"] == "corrected" { "corrected" } else { "final" },
        "code": {"text": row["metric"]}, "subject": patient_ref, "device": {"reference": format!("Device/{device}")},
        "effectivePeriod": {"start": row["starts_at"], "end": row["ends_at"]},
        "method": {"text": format!("{} ({}) / {}",
            method["method_key"].as_str().unwrap_or_default(),
            method["method_version"].as_str().unwrap_or_default(),
            row["statistic"].as_str().unwrap_or_default()
        )},
        "derivedFrom": [{"reference": document, "display": format!("CSV line {}", row["source_row"])}],
    });
    if row["value_numeric"].is_null() {
        obs["dataAbsentReason"] = json!({"coding": [{
            "system": "http://terminology.hl7.org/CodeSystem/data-absent-reason", "code": "unknown"
        }]});
    } else {
        obs["valueQuantity"] = json!({
            "value": row["value_numeric"], "unit": unit, "system": "http://unitsofmeasure.org", "code": code
        });
    }
    if method["sensitive"] == true {
        obs["meta"] =
            json!({"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-Confidentiality", "code": "R"}]});
    }
    if !w.line("fhir/Observation.ndjson", &obs)? {
        return Ok(());
    }
    bump(counts, "Observation", 1);
    if w.line(
        "fhir/Provenance.ndjson",
        &json!({
            "resourceType": "Provenance", "id": id,
            "target": [{"reference": format!("Observation/{id}")}], "recorded": row["recorded_at"],
            "activity": {"text": if row["quality"] == "corrected" { "CSV value corrected in review" } else { "Daily CSV import" }},
            "agent": [{"who": {"display": "OwnHealth"}}],
            "entity": [{"role": "source", "what": {"reference": document, "display": format!("CSV line {}", row["source_row"])}}]
        }),
    )? {
        bump(counts, "Provenance", 1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resource_type_with_a_path_is_not_a_zip_entry_name() {
        assert!(safe_resource_type("Observation"));
        assert!(safe_resource_type("MedicationStatement"));
        for bad in ["", "../../x", "a/b", "a\\b", "x.ndjson", "Obs ervation"] {
            assert!(!safe_resource_type(bad), "{bad:?}");
        }
    }

    #[test]
    fn safe_name_matches_python() {
        assert_eq!(
            safe_name(Some("a/b/LabNorte 2026-09-14.pdf")),
            "LabNorte_2026-09-14.pdf"
        );
        assert_eq!(safe_name(Some("..hidden")), "hidden");
        assert_eq!(safe_name(None), "file");
        assert_eq!(safe_name(Some("análisis.pdf")), "an_lisis.pdf");
    }

    #[test]
    fn ensure_ascii_escapes_like_python() {
        assert_eq!(ensure_ascii("\"Lucía\" 😀"), "\"Luc\\u00eda\" \\ud83d\\ude00");
    }

    #[test]
    fn location_is_pythons_json_dumps() {
        let id = Uuid::nil();
        assert_eq!(
            location(id, Some(1), Some(&[56.0, 600.45, 1.0, 2.5])),
            format!("{{\"document_id\": \"{id}\", \"page\": 1, \"bbox\": [56.0, 600.45, 1.0, 2.5]}}")
        );
    }

    #[test]
    fn merge_has_member_dedups_existing_and_incoming_in_order() {
        let mut obj = Map::new();
        obj.insert(
            "hasMember".into(),
            json!([
                {"reference": "Observation/a"},
                {"reference": "Observation/b"},
                {"reference": "Observation/a"},
            ]),
        );
        merge_has_member(
            &mut obj,
            vec![
                json!({"reference": "Observation/b"}),
                json!({"reference": "Observation/c"}),
                json!({"reference": "Observation/c"}),
            ],
        );
        let refs: Vec<&str> = obj["hasMember"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["reference"].as_str())
            .collect();
        assert_eq!(refs, vec!["Observation/a", "Observation/b", "Observation/c"]);
    }

    #[test]
    fn panel_members_for_status_links_both_current_and_historical_roots() {
        // When root R and component A have superseded + current versions while component B
        // remained current, the historical root links old A AND unchanged B per part, and the
        // current root links new A and B.
        let mixed = vec![
            (
                "component0".to_string(),
                "Observation/a-old".to_string(),
                Some("superseded".to_string()),
            ),
            (
                "component0".to_string(),
                "Observation/a-new".to_string(),
                Some("current".to_string()),
            ),
            (
                "component1".to_string(),
                "Observation/b-cur".to_string(),
                Some("current".to_string()),
            ),
        ];
        assert_eq!(
            panel_members_for_status(&mixed, Some("superseded")),
            vec![
                json!({"reference": "Observation/a-old"}),
                json!({"reference": "Observation/b-cur"}),
            ]
        );
        assert_eq!(
            panel_members_for_status(&mixed, Some("current")),
            vec![
                json!({"reference": "Observation/a-new"}),
                json!({"reference": "Observation/b-cur"}),
            ]
        );
    }
}
