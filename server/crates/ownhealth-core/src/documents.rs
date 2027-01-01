//! Documents (one row per stored file per profile) and the upload dispatcher (`core/documents.py`).
//!
//! The same bytes uploaded twice for one profile are one document with two `document_source`
//! rows. `dispatch_upload` sniffs a stored blob and enqueues the import job of the lane that
//! handles it.

pub mod import_transfer;
pub mod page_words;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;

use serde_json::{Map, Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::blobs::{BlobError, BlobOwner, BlobStore, sha256_hex_to_bytes};
use crate::error::{Error, Result};
use crate::ids::token_hex;
use crate::jobs::{EnqueueOptions, enqueue, pdf_import_stopped_waiting};
use crate::lock_set::{BlobMode, LockSet};
use crate::review_locks::DocumentState;

/// pdf | image | apple_health_zip | fhir_json | fhir_ndjson | genome_facts | vcf | tbi | gadgetbridge_db |
/// libreview_csv | dexcom_clarity_csv | garmin_zip | strava_zip | fitbit_takeout | broken_zip | zip_directory_limit |
/// ccda | unknown
pub type UploadKind = &'static str;

/// The import job of each upload kind that has one. The one list for an upload ([`job_kind`]), for the exports a
/// retraction imports again (`retract::reimport_kind`) and for a stored document a move imports again ([`stored_job`]).
const IMPORTS: [(UploadKind, &str); 14] = [
    ("pdf", "import.pdf"),
    ("fit", "import.fit"),
    ("fit_gz", "import.fit"),
    ("apple_health_zip", "import.apple_health"),
    ("garmin_zip", "import.garmin_zip"),
    ("strava_zip", "import.strava_zip"),
    ("fitbit_takeout", "import.fitbit_takeout"),
    ("fhir_json", "import.fhir_bundle"),
    ("fhir_ndjson", "import.fhir_bundle"),
    ("genome_facts", "import.genome_facts"),
    ("gadgetbridge_db", "import.gadgetbridge"),
    ("libreview_csv", "import.cgm_csv"),
    ("dexcom_clarity_csv", "import.cgm_csv"),
    ("ccda", "import.ccda"),
];

/// Job kind per upload kind. Handlers: import.pdf (lane B), import.fhir_bundle and
/// import.apple_health (lane C), import.genome_facts (lane D).
pub fn job_kind(kind: &str) -> Option<&'static str> {
    IMPORTS.iter().find(|(k, _)| *k == kind).map(|(_, job)| *job)
}

/// The job that reads a stored document of `mime` again: the one that stores documents of it, and `import.pdf` for a
/// photo of a type that uploads take. None for a file that no import reads (an archive's support file, a WebP label
/// photo, a SMART Health Card). A CSV or JSON-lines document can also be a file that no import reads: only the caller,
/// who has its flags, can tell. A new writer that stores documents of a type outside `IMPORTS` gets None here too, and
/// no test notices: if an import reads that type, add it to the list.
pub fn stored_job(mime: &str) -> Option<&'static str> {
    if matches!(mime, "image/png" | "image/jpeg" | "image/heic") {
        return Some("import.pdf");
    }
    IMPORTS
        .iter()
        .find(|(kind, _)| stored_mime(kind) == Some(mime))
        .map(|(_, job)| *job)
}

pub fn mime(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "pdf" => "application/pdf",
        "fit" => "application/vnd.ant.fit",
        "fit_gz" => "application/gzip",
        "fhir_json" => "application/fhir+json",
        "fhir_ndjson" => "application/fhir+ndjson",
        "apple_health_zip" | "garmin_zip" | "strava_zip" | "fitbit_takeout" => "application/zip",
        "genome_facts" => "application/json",
        "vcf" => "application/gzip",
        "tbi" => "application/octet-stream",
        "gadgetbridge_db" => "application/vnd.sqlite3",
        "libreview_csv" | "dexcom_clarity_csv" => "text/csv",
        "ccda" => "application/hl7-cda+xml",
        _ => return None,
    })
}

/// The mime of the document a Garmin export's import stores: its readings as JSON lines, not the zip.
pub const GARMIN_READINGS_MIME: &str = "application/x-ndjson";

/// The mime of the projected Strava readings, used to route moves and replays.
pub const STRAVA_READINGS_MIME: &str = "application/vnd.ownhealth.strava+ndjson";

/// The mime of the projected Fitbit Takeout readings, used to route moves and replays.
pub const FITBIT_READINGS_MIME: &str = "application/vnd.ownhealth.fitbit-readings+ndjson";

/// The stored mime of an upload. Garmin, Strava and Fitbit Takeout exports keep a projection of the archive.
pub fn stored_mime(kind: &str) -> Option<&'static str> {
    match kind {
        "garmin_zip" => Some(GARMIN_READINGS_MIME),
        "strava_zip" => Some(STRAVA_READINGS_MIME),
        "fitbit_takeout" => Some(FITBIT_READINGS_MIME),
        _ => mime(kind),
    }
}

/// The upload kinds whose other exports are imported again when one is retracted, with the flag their
/// import writes: Gadgetbridge (samples adopted with `Conflict::Adopt`), the LibreView and Clarity
/// CSV exports (one job for both; readings kept by the first file with `Conflict::Keep`), Garmin,
/// Strava and Fitbit Takeout account exports (readings kept by the first export, from the readings
/// document each one stores) and Apple Health exports (readings, ECGs and clinical records kept by the first
/// export). The other active exports of one of these kinds on the same profile are its peers: a retraction locks
/// them with the export (`review_locks::DocumentState::peers`).
pub const REIMPORTED_EXPORTS: [(&str, &str); 6] = [
    ("apple_health_zip", "apple_health"),
    ("gadgetbridge_db", "gadgetbridge"),
    ("libreview_csv", "cgm_csv"),
    ("garmin_zip", "garmin"),
    ("strava_zip", "strava"),
    ("fitbit_takeout", "fitbit_takeout"),
];

/// The other active exports of the same reimported kind and profile as each of `documents`, by id: the
/// rows a retraction of one of them imports again (`retract::reimport_kind`).
pub(crate) async fn export_peers(conn: &mut PgConnection, documents: &[Uuid]) -> Result<Vec<Uuid>> {
    export_peers_on(conn, documents, None).await
}

/// [`export_peers`] on profile `on` only: the peers of the owner a plan already read and locks, never
/// those of an owner a move committed meanwhile.
pub(crate) async fn export_peers_on(
    conn: &mut PgConnection,
    documents: &[Uuid],
    on: Option<Uuid>,
) -> Result<Vec<Uuid>> {
    let (mimes, flags): (Vec<&str>, Vec<&str>) = REIMPORTED_EXPORTS
        .iter()
        .map(|(kind, flag)| (stored_mime(kind).unwrap_or_default(), *flag))
        .unzip();
    Ok(sqlx::query_scalar(
        "select distinct o.id from document d \
         join unnest($2::text[], $3::text[]) k(mime, flag) on k.mime = d.mime \
         join document o on o.profile_id = d.profile_id and o.mime = d.mime and o.id <> d.id \
         and o.flags ? k.flag and o.status = 'active' \
         where d.id = any($1) and ($4::uuid is null or o.profile_id = $4) order by o.id",
    )
    .bind(documents)
    .bind(&mimes)
    .bind(&flags)
    .bind(on)
    .fetch_all(conn)
    .await?)
}

/// The state of the reading that an active device export among `documents` still owes: `queued` while a job of its
/// own import that names it waits or runs, else `failed`. An import writes its mark (`flags.import`) with its readings,
/// and a move or the retraction of another export clears the mark and leaves the export's own flag. So an export with
/// its flag and no mark has readings to bring back, whatever became of the job, and one that is absent here owes none.
/// The move of an Apple Health export clears its flag too: that is a first import again, and its job names the profile.
/// Only its own import counts: other jobs name a document too (`blobs.drop_moved`). It says nothing about what the file
/// holds, so every reader who may see the document may see it. An upload of the same file names no document, so it
/// changes the answer only once it is done.
pub async fn owed_readings(conn: &mut PgConnection, documents: &[Uuid]) -> Result<HashMap<Uuid, &'static str>> {
    let mimes = REIMPORTED_EXPORTS.map(|(kind, _)| stored_mime(kind).unwrap_or_default());
    let flags = REIMPORTED_EXPORTS.map(|(_, flag)| flag);
    let imports = REIMPORTED_EXPORTS.map(|(kind, _)| job_kind(kind).unwrap_or_default());
    let owed: Vec<(Uuid, bool)> = sqlx::query_as(
        "select d.id, exists (select 1 from job j where j.kind = k.job and j.state in ('queued', 'running') \
         and j.payload->>'document_id' = d.id::text) \
         from document d join unnest($2::text[], $3::text[], $4::text[]) k(mime, flag, job) \
         on k.mime = d.mime and d.flags ? k.flag \
         where d.id = any($1) and d.status = 'active' and jsonb_typeof(d.flags->'import') is distinct from 'object'",
    )
    .bind(documents)
    .bind(&mimes[..])
    .bind(&flags[..])
    .bind(&imports[..])
    .fetch_all(conn)
    .await?;
    Ok(owed
        .into_iter()
        .map(|(id, waits)| (id, if waits { "queued" } else { "failed" }))
        .collect())
}

/// The flag and lock key for imports that release their original archive.
pub(crate) fn projected_export(kind: &str) -> Option<&'static str> {
    match kind {
        "garmin_zip" => Some("garmin"),
        "strava_zip" => Some("strava"),
        "fitbit_takeout" => Some("fitbit_takeout"),
        _ => None,
    }
}

/// The service folder and relative member path of a Fitbit or Google Health Takeout export.
/// The archive may contain the service folder directly or inside a Takeout directory. The
/// AppleDouble twins a Mac adds (`__MACOSX/…`, `._name`) hold no readings and are not members.
pub fn fitbit_takeout_path(name: &str) -> Option<(&str, &str)> {
    if name.starts_with("__MACOSX/") || name.rsplit('/').next().is_some_and(|base| base.starts_with("._")) {
        return None;
    }
    let mut start = 0;
    let mut parent: &str = "";
    for (end, _) in name.match_indices('/') {
        let part = &name[start..end];
        let service = part.eq_ignore_ascii_case("Fitbit") || part.eq_ignore_ascii_case("Google Health");
        if service && (start == 0 || parent.eq_ignore_ascii_case("Takeout")) {
            return Some((&name[..end], &name[end + 1..]));
        }
        start = end + 1;
        parent = part;
    }
    None
}

/// Recognized outer members of a Garmin account export. The leading directories vary between
/// exports and can also change when the person repacks the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GarminMember {
    Daily,
    Sleep,
    Weight,
    BloodPressure,
    Hrv,
    FitZip,
}

impl GarminMember {
    pub fn from_name(name: &str) -> Option<Self> {
        let base = name.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
        let (stem, ext) = base.rsplit_once('.')?;
        let named = |tag: &str| {
            stem == tag
                || stem.strip_prefix(tag).is_some_and(|rest| rest.starts_with('_'))
                || stem.strip_suffix(tag).is_some_and(|rest| rest.ends_with('_'))
        };
        Some(match ext {
            "zip" if named("uploadedfiles") => Self::FitZip,
            "json" if named("udsfile") => Self::Daily,
            "json" if named("sleepdata") => Self::Sleep,
            "json" if named("userbiometrics") => Self::Weight,
            "json" if named("bloodpressurefile") => Self::BloodPressure,
            "json" if named("healthstatusdata") => Self::Hrv,
            _ => return None,
        })
    }
}

/// Serialize import, replay, retraction and move for a profile's exports of this kind.
pub async fn lock_exports(conn: &mut PgConnection, profile_id: Uuid, flag: &str) -> Result<()> {
    crate::lock_set::lock_exports(conn, profile_id, flag).await
}

/// How much of an XML member is unpacked to read its root element.
const APPLE_HEALTH_SNIFF_BYTES: u64 = 4096;
/// How many XML members of one zip the upload sniffer opens to read their root element.
const APPLE_HEALTH_SNIFF_MEMBERS: usize = 16;

/// Who asks `apple_health_exports`, and so how far it looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportScan {
    /// The upload sniffer: at most `APPLE_HEALTH_SNIFF_MEMBERS` XML members, its bound on what a
    /// request makes the server unpack. It needs one export, so a member it cannot decide on is none.
    Upload,
    /// The importer, a job that runs after the zip's member count is checked: every XML member. A
    /// member it cannot decide on (a read error, or no root element in the first 4 KB) counts as an
    /// export, so a zip it is unsure about is refused instead of imported in part.
    Import,
}

/// The members of a zip that are the main file of an Apple Health export, by index. iOS names that
/// file in the phone's language: `export.xml`, `exportar.xml` in Portuguese, `exportación.xml` in
/// Spanish (decomposed, and without the zip's UTF-8 flag), and some iOS versions write `Export.xml`.
/// So a member counts when its file name is `export.xml` in any case, or when it is another XML file
/// whose root element is `HealthData`; that test does not depend on how the name was decoded. How
/// many members are opened, and what an undecided one counts as, depends on `scan`. The upload
/// sniffer skips the clinical-document twin (`export_cda.xml`, `exportación_cda.xml`) unread: its
/// root is `ClinicalDocument`, so that only saves a read and a place under its bound. The importer
/// reads it like any other member, so a `HealthData` file under such a name is still a second
/// export. The importer needs exactly one.
pub fn apple_health_exports<R: Read + Seek>(archive: &mut zip::ZipArchive<R>, scan: ExportScan) -> Vec<usize> {
    let mut found = Vec::new();
    let mut sniffed = 0;
    for index in 0..archive.len() {
        let Some(Ok(name)) = archive.name_for_index(index) else {
            continue;
        };
        let base = name.rsplit('/').next().unwrap_or_default().to_lowercase();
        if base == "export.xml" {
            found.push(index);
            continue;
        }
        if !base.ends_with(".xml") {
            continue;
        }
        if scan == ExportScan::Upload && (base.ends_with("_cda.xml") || sniffed == APPLE_HEALTH_SNIFF_MEMBERS) {
            continue;
        }
        sniffed += 1;
        let mut head = Vec::new();
        let read = archive
            .by_index(index)
            .map_err(std::io::Error::other)
            .and_then(|member| member.take(APPLE_HEALTH_SNIFF_BYTES).read_to_end(&mut head));
        let health_data = match read {
            // a member shorter than the head that names no root element has none
            Ok(_) => health_data_root(&head).or((head.len() < APPLE_HEALTH_SNIFF_BYTES as usize).then_some(false)),
            Err(error) => {
                tracing::debug!(member = index, %error, "a zip member could not be read for its root element");
                None
            }
        };
        if health_data.unwrap_or(scan == ExportScan::Import) {
            found.push(index);
        }
    }
    found
}

/// A zip whose member list cannot be read (a download cut short) is `broken_zip`, so the refusal can say so.
fn classify_zip(reader: impl Read + Seek) -> UploadKind {
    let mut archive = match crate::zip_directory::open(reader) {
        Ok(archive) => archive,
        Err(zip::result::ZipError::UnsupportedArchive(crate::zip_directory::DIRECTORY_LIMIT)) => {
            return "zip_directory_limit";
        }
        Err(_) => return "broken_zip",
    };
    // Apple Health takes precedence over the other exports.
    if !apple_health_exports(&mut archive, ExportScan::Upload).is_empty() {
        return "apple_health_zip";
    }
    let mut kind = "unknown";
    let mut fitbit = false;
    for name in archive.file_names().flatten() {
        fitbit |= fitbit_takeout_path(&name).is_some();
        if GarminMember::from_name(&name).is_some() {
            kind = "garmin_zip";
        }
    }
    if fitbit {
        return "fitbit_takeout";
    }
    if kind == "unknown" && strava_manifest(&archive).is_some() {
        return "strava_zip";
    }
    if kind == "unknown" && chip_in_zip(&mut archive) {
        return crate::genome_raw::CHIP;
    }
    kind
}

/// A vendor's ZIP of a consumer DNA chip export: one of its first few text members reads as one.
fn chip_in_zip<R: Read + Seek>(archive: &mut zip::ZipArchive<R>) -> bool {
    let mut tried = 0;
    for index in 0..archive.len() {
        let Some(Ok(name)) = archive.name_for_index(index) else {
            continue;
        };
        let lower = name.to_lowercase();
        if !(lower.ends_with(".txt") || lower.ends_with(".csv")) {
            continue;
        }
        tried += 1;
        if tried > 5 {
            return false;
        }
        let mut head = Vec::with_capacity(4096);
        let read = archive
            .by_index(index)
            .map_err(std::io::Error::other)
            .and_then(|member| member.take(4096).read_to_end(&mut head));
        if read.is_ok() && crate::genome_raw::is_chip_text(&head) {
            return true;
        }
    }
    false
}

/// Find activities.csv beside the activities folder, including in a repacked export with a wrapper
/// directory. An export of manual activities only has the folder entry and no activity file.
pub fn strava_manifest(archive: &zip::ZipArchive<impl Read + Seek>) -> Option<String> {
    let roots: std::collections::HashSet<_> = archive
        .file_names()
        .flatten()
        .filter_map(|name| {
            let root = name.strip_suffix("activities.csv")?;
            (root.is_empty() || root.ends_with('/')).then(|| root.to_owned())
        })
        .collect();
    if roots.is_empty() {
        return None;
    }
    archive.file_names().flatten().find_map(|name| {
        for (i, _) in name.match_indices("activities/") {
            let root = &name[..i];
            if roots.contains(root) {
                return Some(format!("{root}activities.csv"));
            }
        }
        None
    })
}

/// Whether `head` starts a zip, the one kind `sniff` reads further than the first bytes of.
pub fn is_zip(head: &[u8]) -> bool {
    head.starts_with(b"PK\x03\x04")
}

/// A FIT file header: its size (12 or 14 bytes), then `.FIT` at bytes 8 to 11.
fn is_fit_header(head: &[u8]) -> bool {
    head.len() >= 12 && matches!(head[0], 12 | 14) && &head[8..12] == b".FIT"
}

/// A gzip stream whose first unpacked bytes are a FIT header (only those 12 bytes are unpacked).
fn gzip_holds_fit(head: &[u8]) -> bool {
    let mut first = [0u8; 12];
    flate2::read::MultiGzDecoder::new(head).read_exact(&mut first).is_ok() && is_fit_header(&first)
}

/// Classify an upload from its name and first bytes (and, for zips, its member list).
pub fn sniff(filename: &str, head: &[u8], blob_path: Option<&Path>) -> UploadKind {
    sniff_with_zip(filename, head, || {
        blob_path
            .and_then(|path| std::fs::File::open(path).ok())
            .map_or("unknown", classify_zip)
    })
}

fn jsonl_name(filename: &str) -> bool {
    filename
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("jsonl") || ext.eq_ignore_ascii_case("ndjson"))
}

fn archive_header(reader: impl Read) -> Result<bool> {
    let mut line = Vec::new();
    BufReader::new(reader.take(crate::archive::MAX_BYTES as u64)).read_until(b'\n', &mut line)?;
    Ok(crate::archive::has_header(&line))
}

pub const ARCHIVE_SIDECAR_TOO_LARGE: &str = "A clinical archive sidecar can hold up to 8 MiB.";
pub const ARCHIVE_EXISTING_PDF: &str = "This PDF is already in Documents and was not staged for archive review.";
pub const ARCHIVE_EXISTING_SIDECAR: &str = "These sidecar bytes are already stored as another kind of document.";
pub const ARCHIVE_INVALID_SIDECAR: &str = "Archive JSONL files need a valid format and Clinical archive mode.";
pub const ARCHIVE_UNSUPPORTED_FILE: &str =
    "Clinical archive accepts PDF, image, FHIR, C-CDA, JSONL, text, Markdown and HTML files.";
pub const ARCHIVE_FILE_UNAVAILABLE: &str = "An archive file is unavailable on this profile.";
pub const ARCHIVE_REMOVED_FHIR: &str =
    "This FHIR file was removed from Documents. Clinical archive mode cannot restore it.";

/// Check a spooled upload with the same rules dispatch applies to the stored blob, so a file that
/// dispatch refuses is refused before its blob is published. Ordinary uploads only need the check
/// for JSONL names: that is the only refusal by format that applies to them here.
pub fn check_upload_spool(filename: &str, path: &Path, archive: bool) -> Result<()> {
    if !archive && !jsonl_name(filename) {
        return Ok(());
    }
    let mut file = std::fs::File::open(path)?;
    if jsonl_name(filename) && file.metadata()?.len() > crate::archive::MAX_BYTES as u64 {
        if archive_header(&mut file)? {
            return Err(Error::Upload(ARCHIVE_SIDECAR_TOO_LARGE.into()));
        }
        file.rewind()?;
    }
    let policy = if archive {
        IntakePolicy::Archive
    } else {
        IntakePolicy::Ordinary
    };
    upload_kind(filename, file, policy).map(|_| ())
}

/// The kind of an upload under an intake policy, or the refusal for it.
fn upload_kind(name: &str, mut reader: impl Read + Seek, policy: IntakePolicy) -> Result<UploadKind> {
    let reviewed = matches!(policy, IntakePolicy::Archive | IntakePolicy::Reviewed { .. });
    let kind = sniff_reader(name, &mut reader)?;
    if kind == crate::archive::FORMAT {
        if !reviewed || !crate::archive::valid_archive(&mut reader)? {
            return Err(Error::Upload(ARCHIVE_INVALID_SIDECAR.into()));
        }
        return Ok(kind);
    }
    if matches!(policy, IntakePolicy::Archive) {
        if kind == "unknown"
            && [".txt", ".md", ".html", ".htm"]
                .iter()
                .any(|ext| name.to_ascii_lowercase().ends_with(ext))
        {
            return Ok("archive_support");
        }
        if !matches!(kind, "pdf" | "image" | "fhir_json" | "fhir_ndjson" | "ccda") {
            return Err(Error::Upload(ARCHIVE_UNSUPPORTED_FILE.into()));
        }
    }
    Ok(kind)
}

pub(crate) fn sniff_reader(filename: &str, mut reader: impl Read + Seek) -> Result<UploadKind> {
    if jsonl_name(filename) {
        if archive_header(&mut reader)? {
            return Ok(crate::archive::FORMAT);
        }
        reader.rewind()?;
    }
    let mut head = Vec::with_capacity(4096);
    (&mut reader).take(4096).read_to_end(&mut head)?;
    Ok(sniff_with_zip(filename, &head, || classify_zip(reader)))
}

fn sniff_with_zip(filename: &str, head: &[u8], zip_kind: impl FnOnce() -> UploadKind) -> UploadKind {
    let name = filename.to_lowercase();
    if jsonl_name(filename) && crate::archive::has_header(head) {
        return crate::archive::FORMAT;
    }
    if head.starts_with(b"%PDF-") {
        return "pdf";
    }
    if head.starts_with(b"\x89PNG")
        || head.starts_with(b"\xff\xd8\xff")
        || name.ends_with(".heic")
        || name.ends_with(".heif")
    {
        return "image";
    }
    if head.starts_with(b"SQLite format 3\0") {
        return "gadgetbridge_db";
    }
    if is_zip(head) {
        return zip_kind();
    }
    if name.ends_with(".tbi") {
        return "tbi";
    }
    // reads and alignments: a gzipped FASTQ or a BAM would otherwise read as a gzipped VCF
    if let Some(kind) = crate::genome_raw::reads_kind(&name, head) {
        return kind;
    }
    // a FIT activity file (slice 29), as the device wrote it or gzipped: before the gzip rule below
    if is_fit_header(head) {
        return "fit";
    }
    // a .fit.gz name goes to the FIT importer even when its first block does not unpack, so a damaged
    // one is refused as a damaged FIT file
    if head.starts_with(b"\x1f\x8b") && (gzip_holds_fit(head) || name.ends_with(".fit.gz")) {
        return "fit_gz";
    }
    if name.ends_with(".vcf.gz") || name.ends_with(".vcf.bgz") || head.starts_with(b"\x1f\x8b") {
        return "vcf";
    }
    // Python's bytes.lstrip() strips ASCII whitespace.
    let start = head
        .iter()
        .position(|b| !b" \t\n\r\x0b\x0c".contains(b))
        .unwrap_or(head.len());
    if head[start..].starts_with(b"{") {
        let contains = |needle: &[u8]| head.windows(needle.len()).any(|w| w == needle);
        if contains(b"ownhealth.genome-facts/") {
            return "genome_facts";
        }
        if name.ends_with(".ndjson") {
            return "fhir_ndjson";
        }
        if contains(b"\"resourceType\"") {
            return "fhir_json";
        }
    }
    // a C-CDA document (slice 20): XML whose root element is a ClinicalDocument, before the CSV rule so
    // a comment that quotes a CGM header line does not make it a CSV. One saved as UTF-16 goes to the
    // importer too, which refuses it with what to do.
    if is_clinical_document(head) || utf16_text(head).is_some_and(|t| is_clinical_document(t.as_bytes())) {
        return "ccda";
    }
    // raw genome data OwnGenome reads, not OwnHealth: refused with what to run instead
    if crate::genome_raw::is_vcf_text(head) {
        return crate::genome_raw::VCF_TEXT;
    }
    if crate::genome_raw::is_chip_text(head) {
        return crate::genome_raw::CHIP;
    }
    // csv (slice 28): a CGM export, by the text of its header row
    if let Some(kind) = sniff_cgm_csv(head) {
        return kind;
    }
    "unknown"
}

/// The text of `head` when it starts with a UTF-16 byte order mark (either order); a unit cut at the
/// end is dropped.
fn utf16_text(head: &[u8]) -> Option<String> {
    let le = head.starts_with(b"\xff\xfe");
    if !le && !head.starts_with(b"\xfe\xff") {
        return None;
    }
    let units = head[2..].as_chunks::<2>().0.iter().map(|pair| {
        if le {
            u16::from_le_bytes(*pair)
        } else {
            u16::from_be_bytes(*pair)
        }
    });
    Some(
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect(),
    )
}

/// Whether `head` is XML whose root element is `ClinicalDocument`, with or without a prefix. A byte
/// order mark, the XML declaration, processing instructions and comments may come first. A DOCTYPE
/// is not read past: when a `ClinicalDocument` follows it anywhere in `head`, the file goes to the
/// importer, which refuses every DOCTYPE with its reason.
fn is_clinical_document(head: &[u8]) -> bool {
    let Some(rest) = xml_after_prolog(head) else {
        return false;
    };
    if rest.starts_with(b"<!DOCTYPE") {
        // its internal subset may quote `]` and `>`, so it is not parsed here
        return rest.windows(16).any(|w| w == b"ClinicalDocument");
    }
    let Some(name) = rest.strip_prefix(b"<").and_then(xml_name) else {
        return false;
    };
    name.rsplit(|b| *b == b':').next() == Some(b"ClinicalDocument".as_slice())
}

/// Whether `head` is XML whose root element is `HealthData`, the main file of an Apple Health export:
/// the name its DOCTYPE declares, or the first element when it has none. None when `head` ends before
/// that name does.
fn health_data_root(head: &[u8]) -> Option<bool> {
    let rest = xml_after_prolog(head)?;
    if rest.is_empty() {
        return None;
    }
    let tag = match rest.strip_prefix(b"<!DOCTYPE") {
        Some(doctype) => trim_xml_space(doctype),
        None => match rest.strip_prefix(b"<") {
            Some(tag) => tag,
            None => return Some(false),
        },
    };
    Some(xml_name(tag)? == b"HealthData")
}

/// `head` from its first markup that is not a byte order mark, the XML declaration, a processing
/// instruction, a comment or white space. None when one of those is cut off at the end of `head`.
fn xml_after_prolog(head: &[u8]) -> Option<&[u8]> {
    fn after(rest: &[u8], from: usize, end: &[u8]) -> Option<usize> {
        let at = rest.get(from..)?.windows(end.len()).position(|w| w == end)?;
        Some(from + at + end.len())
    }
    let mut rest = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    loop {
        rest = trim_xml_space(rest);
        let skip = if rest.starts_with(b"<?") {
            after(rest, 2, b"?>")
        } else if rest.starts_with(b"<!--") {
            after(rest, 4, b"-->")
        } else {
            return Some(rest);
        };
        rest = &rest[skip?..];
    }
}

fn trim_xml_space(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b" \t\r\n".contains(b))
        .unwrap_or(bytes.len());
    &bytes[start..]
}

/// The name that starts `tag`, up to white space, `/`, `>` or `[`. None when `tag` ends first.
fn xml_name(tag: &[u8]) -> Option<&[u8]> {
    let end = tag.iter().position(|b| b" \t\r\n/>[".contains(b))?;
    Some(&tag[..end])
}

/// The header cells that name a CGM export, in English, German and Spanish, as `header_key` writes
/// them: (upload kind, timestamp column, record or event type column). Clarity's timestamp column is
/// any header that ends in its format pattern (`Timestamp (YYYY-MM-DDThh:mm:ss)`, `Zeitstempel
/// (JJJJ-MM-TTThh:mm:ss)`, ...), so an empty list there. `ownhealth_devices::cgm_csv` finds the header
/// row of a file with these same names.
pub const CGM_CSV_KINDS: [(UploadKind, &[&str], &[&str]); 2] = [
    (
        "libreview_csv",
        &[
            "device timestamp",
            "gerätezeitstempel",
            "sello de tiempo del dispositivo",
        ],
        &["record type", "aufzeichnungstyp", "tipo de registro"],
    ),
    (
        "dexcom_clarity_csv",
        &[],
        &["event type", "ereignisart", "ereignistyp", "tipo de evento"],
    ),
];

/// The end of a Clarity timestamp header, whatever the language (`header_key` form).
pub const CLARITY_TIME_SUFFIX: &str = "thh:mm:ss)";

/// The lines a CGM export may hold before its header row (LibreView writes one metadata line).
pub const CGM_CSV_HEADER_LINES: usize = 8;

/// A file's text: UTF-8 without its byte order mark, or Latin-1 when it is not UTF-8 (an export saved
/// again by a spreadsheet). A UTF-8 sequence cut at the end (a file's first bytes) is dropped.
pub fn decode_text(bytes: &[u8]) -> Cow<'_, str> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(e) if e.error_len().is_none() => {
            Cow::Borrowed(std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or_default())
        }
        Err(_) => Cow::Owned(bytes.iter().map(|b| char::from(*b)).collect()),
    }
}

/// The separator of a CSV header line: the one of `,` `;` and tab that splits it into the most cells.
/// A separator inside a quoted cell (`"Notes;;"`) splits nothing, so it does not count.
pub fn csv_delimiter(line: &str) -> u8 {
    let mut quoted = false;
    let outside: Vec<u8> = line
        .bytes()
        .filter(|b| {
            if *b == b'"' {
                quoted = !quoted;
            }
            !quoted
        })
        .collect();
    (*b",;\t")
        .into_iter()
        .max_by_key(|d| outside.iter().filter(|b| *b == d).count())
        .unwrap_or(b',')
}

/// A header cell as the CGM tables write it: unquoted, without a byte order mark, trimmed, lowercase,
/// with runs of spaces as one.
pub fn header_key(cell: &str) -> String {
    let c = cell.trim().trim_start_matches('\u{feff}').trim().trim_matches('"');
    let c = c.replace("\"\"", "\"");
    c.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// The cells of one CSV line split at `d`, as a CSV reader splits them: a separator inside a quoted cell
/// (`"Notes,Event Type"`) splits nothing, and the quotes stay for [`header_key`] to take off.
fn csv_cells(line: &str, d: char) -> Vec<&str> {
    let (mut cells, mut start, mut quoted) = (Vec::new(), 0, false);
    for (i, c) in line.char_indices() {
        if c == '"' {
            quoted = !quoted;
        } else if c == d && !quoted {
            cells.push(&line[start..i]);
            start = i + c.len_utf8();
        }
    }
    cells.push(&line[start..]);
    cells
}

/// The CGM export kind a header line names, if it is one. A name inside a quoted cell with other text
/// (`"Notes,Event Type,Details"`) is not a header cell, as the importer's CSV reader reads it.
pub fn cgm_csv_kind(line: &str) -> Option<UploadKind> {
    let d = char::from(csv_delimiter(line));
    let cells: Vec<String> = csv_cells(line, d).into_iter().map(header_key).collect();
    let has = |names: &[&str]| cells.iter().any(|c| names.contains(&c.as_str()));
    CGM_CSV_KINDS.iter().find_map(|(kind, time, types)| {
        let time_ok = if time.is_empty() {
            cells.iter().any(|c| c.ends_with(CLARITY_TIME_SUFFIX))
        } else {
            has(time)
        };
        (time_ok && has(types)).then_some(*kind)
    })
}

fn sniff_cgm_csv(head: &[u8]) -> Option<UploadKind> {
    if head.contains(&0) {
        return None;
    }
    decode_text(head)
        .lines()
        .take(CGM_CSV_HEADER_LINES)
        .find_map(cgm_csv_kind)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentRef {
    pub id: Uuid,
    pub created: bool,
    pub reactivated: bool,
}

/// The `document.doc_type` check constraint (migration 1221; `check_mirror.rs` keeps them equal).
pub const DOC_TYPES: [&str; 9] = [
    "lab_report",
    "imaging_report",
    "discharge",
    "prescription",
    "genomics",
    "ecg",
    "other",
    WEARABLES_DOC_TYPE,
    CYCLE_DOC_TYPE,
];

/// The `doc_type` of a raw wearables export: a FIT activity file (`import.fit`) and a Gadgetbridge
/// database (`import.gadgetbridge`) today. Every wearables importer stores its file with this type, so a
/// wearables document needs `read:wearables` (not `read:records`) to be listed, opened or downloaded:
/// it holds every reading, and a FIT file held the route.
pub const WEARABLES_DOC_TYPE: &str = "wearables";

/// Whether the document `doc` (a table alias, like `d`) is part of the medical record, as a SQL
/// boolean: every document but a raw wearables export. A wearables export is dated by its first
/// activity, but a run is no medical record, and its readings are on the Wearables screen under
/// read:wearables. So every reader that takes documents by date or cites them (the timeline, the
/// record gaps and their visits, the evidence of a Due decision) leaves wearables exports out through
/// this one rule. The original of a cycle CSV import ([`CYCLE_DOC_TYPE`]) is left out the same way:
/// its rows are on the Cycle page, and the file is no visit.
pub fn record_document_sql(doc: &str) -> String {
    format!("({doc}.doc_type is null or {doc}.doc_type not in ('{WEARABLES_DOC_TYPE}', '{CYCLE_DOC_TYPE}'))")
}

/// The `doc_type` of the original of a cycle CSV import (`ownhealth_core::cycle_csv`). [`scope_for`]
/// gives it the read key [`crate::access::CYCLE_DATA`]: read:records and read:sensitive from one
/// grant before the file shows at all, in a list, a search, a count or an export. Set when the import
/// stores the file, so every generic reader classifies it without knowing about the cycle history.
pub const CYCLE_DOC_TYPE: &str = "cycle";

/// The `document_source.channel` check constraint: how one arrival came in.
pub const CHANNELS: [&str; 22] = [
    "upload",
    "fhir",
    "apple_health",
    "email",
    "folder",
    "paperless",
    "manual",
    "genome",
    "demo",
    "share",
    "shortcut",
    "health_auto_export",
    "gadgetbridge",
    "nightscout",
    "smart",
    "bluebutton",
    "shl",
    "shc",
    "ccda",
    "openwearables",
    "dexcom",
    "imaging",
];

/// The `source_ref` of a Blue Button arrival whose file holds the whole answer of the claim search. It
/// belongs to the arrival: the same bytes can come from a pull whose claim search failed.
pub const CLAIMS_ANSWERED: &str = "claims";

#[derive(Debug, Clone, PartialEq)]
pub struct NewDocument<'a> {
    pub household_id: Uuid,
    pub profile_id: Option<Uuid>,
    pub blob_sha256: &'a str,
    pub mime: &'a str,
    pub size_bytes: i64,
    pub filename: Option<&'a str>,
    /// One of [`CHANNELS`].
    pub channel: &'a str,
    pub source_ref: Option<&'a str>,
    pub pages: Option<i32>,
    pub doc_type: Option<&'a str>,
    /// The inbox it came through (`source.id`), on the document and its `document_source` row.
    pub source_id: Option<Uuid>,
    /// The original this is an unlocked copy of (a password PDF).
    pub derived_from: Option<Uuid>,
}

impl<'a> NewDocument<'a> {
    pub fn upload(
        household_id: Uuid,
        profile_id: Option<Uuid>,
        blob_sha256: &'a str,
        mime: &'a str,
        size_bytes: i64,
    ) -> Self {
        NewDocument {
            household_id,
            profile_id,
            blob_sha256,
            mime,
            size_bytes,
            filename: None,
            channel: "upload",
            source_ref: None,
            pages: None,
            doc_type: None,
            source_id: None,
            derived_from: None,
        }
    }
}

/// Python `(filename or "")[:255] or None`: at most 255 characters, empty means none.
fn short_filename(f: Option<&str>) -> Option<String> {
    let s: String = f.unwrap_or("").chars().take(255).collect();
    (!s.is_empty()).then_some(s)
}

/// The start of the status reason of a row retracted with its document (`POST
/// /api/documents/{id}/retract`). An imaging study with that reason comes back when a person who may
/// change its profile uploads the document again ([`restore_studies`]).
pub const RETRACTED_WITH_DOCUMENT: &str = "document retracted: ";

/// The status reason of a row withdrawn because its document moved to another profile, and the decision reason of the
/// review items the move closed.
pub const MOVED_WITH_DOCUMENT: &str = "document moved to another profile";

/// The flag of a document that left together with the export that brought it (an Apple Health export's ECG).
/// Another export that holds the same file brings back only a document with this flag: the status reason cannot
/// tell, because a person can type any text there. It goes when the document is active again, whoever sent it.
pub const LEFT_WITH_EXPORT: &str = "left_with_export";

/// The profile of each imaging study retracted with document `document_id` (its report), each study
/// locked: the profiles [`restore_studies`] could bring a study back on, for the caller to check its
/// grant on. None while the document itself is not active: the status is read under its row lock,
/// which a retraction holds until it commits, so an upload that found the document active (and did
/// not bring it back) brings back no study a retraction took meanwhile.
pub async fn retracted_study_profiles(conn: &mut PgConnection, document_id: Uuid) -> Result<BTreeSet<Uuid>> {
    crate::review_locks::lock_retracted_study_profiles(conn, document_id).await
}

/// Brings back each imaging study on one of `profiles` that was retracted with document
/// `document_id` (its report), with the status it had (`retracted_from`); its row and its pixels
/// stayed. A study retracted for another reason, or on another profile, stays retracted. The number
/// brought back.
pub async fn restore_studies(conn: &mut PgConnection, document_id: Uuid, profiles: &[Uuid]) -> Result<u64> {
    let done = sqlx::query(
        "update imaging_study set status = coalesce(retracted_from, 'current'), status_reason = null, \
         retracted_from = null \
         where report_document_id = $1 and status = 'retracted' and starts_with(status_reason, $2) \
         and profile_id = any($3)",
    )
    .bind(document_id)
    .bind(RETRACTED_WITH_DOCUMENT)
    .bind(profiles)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// Which deduplication family a document belongs to (`document_profile_blob`'s third key column,
/// `(doc_type is not distinct from 'cycle')`): cycle CSV originals never collide with ordinary
/// documents holding the same bytes on the same profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentFamily {
    Ordinary,
    Cycle,
}

impl DocumentFamily {
    pub fn of_doc_type(doc_type: Option<&str>) -> Self {
        if doc_type == Some(CYCLE_DOC_TYPE) {
            Self::Cycle
        } else {
            Self::Ordinary
        }
    }

    pub fn is_cycle(self) -> bool {
        matches!(self, Self::Cycle)
    }
}

/// One document row returned by [`find_by_blob`].
#[derive(Debug, Clone)]
pub struct BlobDocument {
    pub id: Uuid,
    pub status: String,
}

/// Find the document holding `sha256` for `(household_id, profile_id)` in `family`, using the
/// `document_profile_blob` unique index `(coalesce(profile_id, household_id), blob_sha256, (doc_type is not distinct from 'cycle'))`.
pub async fn find_by_blob(
    conn: &mut PgConnection,
    household_id: Option<Uuid>,
    profile_id: Option<Uuid>,
    sha256: &[u8],
    family: DocumentFamily,
) -> Result<Option<BlobDocument>> {
    let row: Option<(Uuid, String)> = match (profile_id, household_id) {
        (Some(pid), Some(hid)) => {
            sqlx::query_as(
                "select id, status from document \
             where coalesce(profile_id, household_id) = coalesce($1, $2) \
               and blob_sha256 = $3 \
               and (doc_type is not distinct from 'cycle') = $4",
            )
            .bind(Some(pid))
            .bind(hid)
            .bind(sha256)
            .bind(family.is_cycle())
            .fetch_optional(conn)
            .await?
        }
        (None, Some(hid)) => {
            sqlx::query_as(
                "select id, status from document \
             where coalesce(profile_id, household_id) = $1 \
               and profile_id is null \
               and blob_sha256 = $2 \
               and (doc_type is not distinct from 'cycle') = $3",
            )
            .bind(hid)
            .bind(sha256)
            .bind(family.is_cycle())
            .fetch_optional(conn)
            .await?
        }
        (Some(pid), None) => {
            sqlx::query_as(
                "select id, status from document \
             where coalesce(profile_id, household_id) = $1 \
               and profile_id = $1 \
               and blob_sha256 = $2 \
               and (doc_type is not distinct from 'cycle') = $3",
            )
            .bind(pid)
            .bind(sha256)
            .bind(family.is_cycle())
            .fetch_optional(conn)
            .await?
        }
        (None, None) => return Ok(None),
    };
    Ok(row.map(|(id, status)| BlobDocument { id, status }))
}

/// Up to `limit` document IDs across any profile or family that name `sha256` (for operator
/// error reporting when sealing plain files).
pub async fn find_ids_by_blob_any_profile(conn: &mut PgConnection, sha256: &[u8], limit: i64) -> Result<Vec<Uuid>> {
    Ok(
        sqlx::query_scalar("select id from document where blob_sha256 = $1 order by id limit $2")
            .bind(sha256)
            .bind(limit)
            .fetch_all(conn)
            .await?,
    )
}

/// Insert a document or return the existing one for the same profile, bytes, and deduplication family.
pub async fn create_document(conn: &mut PgConnection, d: &NewDocument<'_>) -> Result<DocumentRef> {
    store_document(conn, d, true, false).await
}

/// Create a document after its profile has already been locked against deletion.
/// Imaging imports keep a key-share lock through Orthanc I/O and report filing.
pub async fn create_document_on_locked_profile(conn: &mut PgConnection, d: &NewDocument<'_>) -> Result<DocumentRef> {
    store_document(conn, d, true, true).await
}

/// Store a file approved before it had a document. A document that appeared in the meantime
/// keeps its current lifecycle, even if the file has the same hash.
pub async fn create_document_without_reactivation(conn: &mut PgConnection, d: &NewDocument<'_>) -> Result<DocumentRef> {
    store_document(conn, d, false, false).await
}

async fn store_document(
    conn: &mut PgConnection,
    d: &NewDocument<'_>,
    reactivate: bool,
    profile_locked: bool,
) -> Result<DocumentRef> {
    let sha = sha256_hex_to_bytes(d.blob_sha256)?;
    let mut tx = conn.begin().await?;
    let conn = &mut *tx;
    if let Some(p) = d.profile_id {
        if profile_locked {
            // The imaging report filing holds its upload's and its study's rows, and only then learns
            // the report's bytes: its file lock comes after rows, out of the order. Waiting there could
            // close a cycle: an upload holding this file exclusively can wait for a document that a
            // retraction holds while the retraction waits for the study. So the lock never waits, and a
            // file another write holds sends the import to run again.
            if !crate::lock_set::try_shared_blob_out_of_order(conn, p, d.blob_sha256).await? {
                return Err(Error::Lifecycle(
                    "another write holds the report's file; the import runs again".into(),
                ));
            }
        } else {
            crate::review_locks::lock_blob_for_upload(conn, p, d.blob_sha256).await?;
        }
    }
    let family = DocumentFamily::of_doc_type(d.doc_type);
    let row = find_by_blob(&mut *conn, Some(d.household_id), d.profile_id, &sha, family).await?;
    // The same bytes uploaded again after a retraction bring the document back; its import runs
    // again (the retraction cleared the import flags). A file that an export brought belongs to nobody until its
    // importer names the export again: whoever sent it on its own keeps it when that export leaves.
    let reactivated = reactivate && row.as_ref().is_some_and(|r| r.status == "retracted");
    if reactivated && let Some(r) = &row {
        sqlx::query(
            "update document set status = 'active', status_reason = null, \
             flags = flags - $2::text - 'parent_document'::text where id = $1",
        )
        .bind(r.id)
        .bind(LEFT_WITH_EXPORT)
        .execute(&mut *conn)
        .await?;
        // An imaging study retracted with it stays retracted here: only a person who may change the
        // study's profile brings it back ([`restore_studies`], from `POST /api/imports`).
    }
    let (id, created) = match row {
        Some(r) => (r.id, false),
        None => {
            // A concurrent upload of the same bytes in the same family can insert between the select
            // and here: `document_profile_blob` is the only non-PK unique index on `document`, so
            // `on conflict do nothing` matches both the post-1520 3-column index and pre-1520
            // schemas during upgrade tests.
            let id: Option<Uuid> = sqlx::query_scalar(
                "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, \
                 source_id, derived_from) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
                 on conflict do nothing returning id",
            )
            .bind(d.household_id)
            .bind(d.profile_id)
            .bind(&sha)
            .bind(short_filename(d.filename))
            .bind(d.mime)
            .bind(d.size_bytes)
            .bind(d.pages)
            .bind(d.doc_type)
            .bind(d.source_id)
            .bind(d.derived_from)
            .fetch_optional(&mut *conn)
            .await?;
            match id {
                Some(id) => (id, true),
                None => {
                    let existing = find_by_blob(&mut *conn, Some(d.household_id), d.profile_id, &sha, family)
                        .await?
                        .ok_or_else(|| Error::Lifecycle("concurrent document insert disappeared".into()))?;
                    (existing.id, false)
                }
            }
        }
    };
    if !reactivate && !created {
        crate::lock_set::LockSet::new()
            .document(id, crate::lock_set::RowMode::Update)
            .acquire(&mut *conn)
            .await?;
        let active: bool = sqlx::query_scalar(
            "select status = 'active' and profile_id is not distinct from $2
             from document where id = $1",
        )
        .bind(id)
        .bind(d.profile_id)
        .fetch_one(&mut *conn)
        .await?;
        if !active {
            tx.commit().await?;
            return Ok(DocumentRef {
                id,
                created,
                reactivated,
            });
        }
    }
    sqlx::query("insert into document_source (document_id, channel, source_ref, source_id) values ($1, $2, $3, $4)")
        .bind(id)
        .bind(d.channel)
        .bind(d.source_ref)
        .bind(d.source_id)
        .execute(conn)
        .await?;
    tx.commit().await?;
    Ok(DocumentRef {
        id,
        created,
        reactivated,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFile {
    pub filename: String,
    pub sha256: String,
    pub size: i64,
}

fn job_id_json(id: Option<i64>) -> Value {
    id.map_or(Value::Null, |i| json!(i))
}

/// Create documents and enqueue import jobs for files already in the blob store.
///
/// Returns `{"items": [{filename, kind, sha256, document_id?, duplicate?, job_id?, attached_to?}]}`
/// in the key order Python wrote. A genome-facts file takes the .vcf.gz and .tbi uploaded with
/// it; those alone are refused (`Error::Upload`). Test helper: it takes none of the upload's locks, so
/// only tests (and the `testing` feature) see it; the upload route locks with
/// `review_locks::lock_upload_profiles` and files with [`dispatch_classified_upload_in_zone`].
#[cfg(any(test, feature = "testing"))]
pub async fn dispatch_upload(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    household_id: Uuid,
    profile_id: Uuid,
    files: &[StoredFile],
    actor_user: Option<Uuid>,
) -> Result<Value> {
    dispatch_upload_in_zone(conn, blobs, household_id, profile_id, files, actor_user, None).await
}

/// [`dispatch_upload`] with the time zone the browser sent (an IANA name the caller checked): a CGM
/// export's job carries it (`timezone`), to read the export's wall-clock times when the server has no
/// `OWNHEALTH_TIMEZONE`, or one Postgres does not know. A test helper, as [`dispatch_upload`].
#[cfg(any(test, feature = "testing"))]
pub async fn dispatch_upload_in_zone(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    household_id: Uuid,
    profile_id: Uuid,
    files: &[StoredFile],
    _actor_user: Option<Uuid>,
    zone: Option<&str>,
) -> Result<Value> {
    // A test that runs beside other writers of these documents takes
    // `review_locks::lock_upload_profiles` first, as the upload route does.
    let kinds = classify_uploads(blobs, profile_id, files).await?;
    dispatch_classified_upload_in_zone(conn, household_id, profile_id, files, &kinds, zone).await
}

/// Stage browser archive originals. The worker queues PDF rows for a reviewer.
///
/// The caller classified the files with [`classify_archive_uploads`] before any lock, took the
/// profile's archive turn (`archive::lock_profile`, right after its profile and grant locks) and then
/// the upload's locks (`review_locks::lock_upload_profiles`): the profile, the files and the documents
/// that hold them. So the reads here need no lock of their own.
pub async fn dispatch_archive_upload(
    conn: &mut PgConnection,
    permission: &crate::access::Permission,
    files: &[StoredFile],
    kinds: &[UploadKind],
) -> Result<Value> {
    if !crate::archive::may_intake(permission) {
        return Err(Error::access_denied(
            "insufficient_scope",
            "Clinical archive intake needs read:records and read:sensitive.",
        ));
    }
    for (file, kind) in files.iter().zip(kinds) {
        let sha = sha256_hex_to_bytes(&file.sha256)?;
        let existing = find_by_blob(
            &mut *conn,
            None,
            Some(permission.profile.id),
            &sha,
            DocumentFamily::Ordinary,
        )
        .await?;
        if let Some(doc) = existing {
            if !file_opens(conn, permission, doc.id).await? {
                return Err(Error::Upload(ARCHIVE_FILE_UNAVAILABLE.into()));
            }
            // A reviewed FHIR job never restores a removed document, so its readings would stay out.
            if doc.status == "retracted" && matches!(*kind, "fhir_json" | "fhir_ndjson") {
                return Err(Error::Upload(ARCHIVE_REMOVED_FHIR.into()));
            }
        }
    }
    let kinds: Vec<(&StoredFile, UploadKind)> = files.iter().zip(kinds.iter().copied()).collect();
    dispatch_classified_uploads(
        conn,
        permission.profile.household_id,
        permission.profile.id,
        &kinds,
        None,
        IntakePolicy::Archive,
    )
    .await
}

/// [`dispatch_upload_in_zone`] for a person who asked to read a CGM export again in `zone`: a file read
/// before in another zone has its readings replaced at the new instants. An ordinary upload keeps the
/// zone the file was first read in, so uploading the same file from another place moves nothing. A test
/// helper, as [`dispatch_upload`]; the upload route files with [`dispatch_classified_upload_rereading_zone`].
#[cfg(any(test, feature = "testing"))]
pub async fn dispatch_upload_rereading_zone(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    household_id: Uuid,
    profile_id: Uuid,
    files: &[StoredFile],
    zone: &str,
) -> Result<Value> {
    let kinds = classify_uploads(blobs, profile_id, files).await?;
    dispatch_classified_upload_rereading_zone(conn, household_id, profile_id, files, &kinds, zone).await
}

/// The kind of each stored file, in order. It reads the files and no database rows, so a caller can
/// classify before it takes any lock.
pub async fn classify_uploads(blobs: &BlobStore, profile_id: Uuid, files: &[StoredFile]) -> Result<Vec<UploadKind>> {
    classify_with_policy(blobs, profile_id, files, IntakePolicy::Ordinary).await
}

/// [`classify_uploads`] under the clinical archive's rules: the archive's own formats, and a refusal
/// for a file the archive does not take.
pub async fn classify_archive_uploads(
    blobs: &BlobStore,
    profile_id: Uuid,
    files: &[StoredFile],
) -> Result<Vec<UploadKind>> {
    classify_with_policy(blobs, profile_id, files, IntakePolicy::Archive).await
}

async fn classify_with_policy(
    blobs: &BlobStore,
    profile_id: Uuid,
    files: &[StoredFile],
    policy: IntakePolicy,
) -> Result<Vec<UploadKind>> {
    let mut kinds = Vec::with_capacity(files.len());
    for f in files {
        let (store, owner, sha, name) = (
            blobs.clone(),
            BlobOwner::Profile(profile_id),
            f.sha256.clone(),
            f.filename.clone(),
        );
        // Off the runtime: a plain file of an older install is hashed once when it opens.
        // ZIP classification reads the central directory and the first bytes of a few XML members.
        let kind = tokio::task::spawn_blocking(move || upload_kind(&name, store.open_seek(owner, &sha)?, policy))
            .await
            .map_err(std::io::Error::other)??;
        kinds.push(kind);
    }
    Ok(kinds)
}

/// The kind of an upload that is not in the blob store yet, read from the file its request spooled: the
/// same bytes and rules as [`classify_uploads`], or [`classify_archive_uploads`] when `archive`, read
/// before the upload takes any lock.
pub async fn classify_spooled(filename: &str, path: &Path, archive: bool) -> Result<UploadKind> {
    let (name, path) = (filename.to_string(), path.to_path_buf());
    let policy = if archive {
        IntakePolicy::Archive
    } else {
        IntakePolicy::Ordinary
    };
    let kind = tokio::task::spawn_blocking(move || upload_kind(&name, std::fs::File::open(&path)?, policy))
        .await
        .map_err(std::io::Error::other)??;
    Ok(kind)
}

/// `dispatch_upload_in_zone` (a test helper) for files [`classify_uploads`] already classified; `kinds` follows
/// `files`. The caller holds the upload's locks (`review_locks::lock_upload_profiles`).
pub async fn dispatch_classified_upload_in_zone(
    conn: &mut PgConnection,
    household_id: Uuid,
    profile_id: Uuid,
    files: &[StoredFile],
    kinds: &[UploadKind],
    zone: Option<&str>,
) -> Result<Value> {
    let kinds: Vec<(&StoredFile, UploadKind)> = files.iter().zip(kinds.iter().copied()).collect();
    dispatch_classified_uploads(conn, household_id, profile_id, &kinds, zone, IntakePolicy::Ordinary).await
}

/// [`dispatch_classified_upload_in_zone`] for a request to read a CGM export again in `zone`
/// ([`dispatch_upload_rereading_zone`]). The caller holds the upload's locks.
pub async fn dispatch_classified_upload_rereading_zone(
    conn: &mut PgConnection,
    household_id: Uuid,
    profile_id: Uuid,
    files: &[StoredFile],
    kinds: &[UploadKind],
    zone: &str,
) -> Result<Value> {
    let kinds: Vec<(&StoredFile, UploadKind)> = files.iter().zip(kinds.iter().copied()).collect();
    dispatch_classified_uploads(
        conn,
        household_id,
        profile_id,
        &kinds,
        Some(zone),
        IntakePolicy::RereadZone,
    )
    .await
}

/// The refusals of a classified upload, in the caller's order, before it takes any lock: a batch that
/// holds a file no importer takes waits for no row of its other files.
pub fn refuse_uploads<'f>(filenames: impl IntoIterator<Item = &'f str>, kinds: &[UploadKind]) -> Result<()> {
    let has_facts = kinds.contains(&"genome_facts");
    for (filename, kind) in filenames.into_iter().zip(kinds.iter().copied()) {
        refusal(filename, kind, has_facts)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum IntakePolicy {
    Ordinary,
    /// Ordinary intake whose CGM exports are read again in the upload's zone on request.
    RereadZone,
    /// Browser clinical-archive originals: their rows wait for a reviewer.
    Archive,
    Reviewed {
        existing: Option<Uuid>,
    },
}

async fn dispatch_classified_uploads(
    conn: &mut PgConnection,
    household_id: Uuid,
    profile_id: Uuid,
    kinds: &[(&StoredFile, UploadKind)],
    zone: Option<&str>,
    policy: IntakePolicy,
) -> Result<Value> {
    // Archive intake is reviewed too: its rows wait for a reviewer.
    let reviewed = matches!(policy, IntakePolicy::Archive | IntakePolicy::Reviewed { .. });
    let has_facts = kinds.iter().any(|(_, k)| *k == "genome_facts");
    // Refuse in the caller's order, before any row is written.
    for (f, kind) in kinds {
        refusal(&f.filename, kind, has_facts)?;
    }
    // Write in the caller's order: the jobs of successive versions of one sample queue in the order they
    // were sent. The caller locked every file and document first, in
    // lock order (`review_locks::lock_upload_profiles`), so filing waits for no other upload.
    let mut items = Vec::with_capacity(kinds.len());
    for (f, kind) in kinds {
        let mut item = Map::new();
        item.insert("filename".into(), json!(f.filename));
        item.insert("kind".into(), json!(kind));
        item.insert("sha256".into(), json!(f.sha256));
        match *kind {
            "vcf" | "tbi" => {
                item.insert("attached_to".into(), json!("genome_facts"));
            }
            crate::archive::FORMAT | "archive_support" => {
                let mime = if *kind == crate::archive::FORMAT {
                    crate::archive::MIME
                } else {
                    "application/octet-stream"
                };
                let r = create_document(
                    &mut *conn,
                    &NewDocument {
                        filename: Some(&f.filename),
                        doc_type: Some("other"),
                        ..NewDocument::upload(household_id, Some(profile_id), &f.sha256, mime, f.size)
                    },
                )
                .await?;
                if r.created {
                    sqlx::query("update document set flags = flags || $2 where id = $1")
                        .bind(r.id)
                        .bind(json!({"sensitive": true, "archive_private": true, "clinical_archive": *kind == crate::archive::FORMAT}))
                        .execute(&mut *conn)
                        .await?;
                }
                let mut promoted = false;
                if !r.created && *kind == crate::archive::FORMAT {
                    let flags: Value = sqlx::query_scalar("select flags from document where id = $1")
                        .bind(r.id)
                        .fetch_one(&mut *conn)
                        .await?;
                    if flags["clinical_archive"] != true {
                        if flags["archive_private"] != true {
                            return Err(Error::Lifecycle(ARCHIVE_EXISTING_SIDECAR.into()));
                        }
                        sqlx::query(
                            "update document set flags = flags || '{\"clinical_archive\":true}', mime = $2, filename = $3 where id = $1",
                        )
                        .bind(r.id)
                        .bind(mime)
                        .bind(short_filename(Some(&f.filename)))
                        .execute(&mut *conn)
                        .await?;
                        promoted = true;
                    }
                }
                item.insert("document_id".into(), json!(r.id));
                item.insert("duplicate".into(), json!(!(r.created || r.reactivated || promoted)));
            }
            "pdf" | "image" => {
                let m = mime(kind).unwrap_or(if f.filename.to_lowercase().ends_with(".png") {
                    "image/png"
                } else {
                    "image/jpeg"
                });
                let r = create_document(
                    &mut *conn,
                    &NewDocument {
                        filename: Some(&f.filename),
                        ..NewDocument::upload(household_id, Some(profile_id), &f.sha256, m, f.size)
                    },
                )
                .await?;
                let archive_pdf = matches!(policy, IntakePolicy::Archive) && *kind == "pdf";
                if archive_pdf && !(r.created || r.reactivated) {
                    let archived: bool = sqlx::query_scalar(
                        "select flags->'archive_source' is not distinct from 'true'::jsonb from document where id = $1",
                    )
                    .bind(r.id)
                    .fetch_one(&mut *conn)
                    .await?;
                    if !archived {
                        return Err(Error::Lifecycle(ARCHIVE_EXISTING_PDF.into()));
                    }
                }
                let new = r.created || r.reactivated;
                // The document of an import that ended unread for want of space: its message asks for the
                // file again, so the file again is no duplicate. A PDF of a clinical archive has to come
                // from the archive again. The caller holds the file exclusively (`lock_upload_profiles`,
                // `lock_upload_duplicate`), so no other upload or arrival of it starts one after this look.
                let again = !new && pdf_import_stopped_waiting(&mut *conn, r.id, archive_pdf, None).await?;
                item.insert("document_id".into(), json!(r.id.to_string()));
                item.insert("duplicate".into(), json!(!(new || again)));
                // Images too: the PDF handler files them as pending_document items.
                if new || again {
                    if reviewed {
                        mark_reviewed_ingest(&mut *conn, r.id).await?;
                    }
                    if archive_pdf {
                        sqlx::query("update document set flags = flags || '{\"archive_source\":true}' where id = $1")
                            .bind(r.id)
                            .execute(&mut *conn)
                            .await?;
                    } else if r.reactivated && *kind == "pdf" {
                        // Archive intake also set reviewed_ingest. An ordinary reupload routes the PDF
                        // as an ordinary upload again; a reviewed one has just set the flag itself.
                        sqlx::query(
                            "update document set flags = flags - 'archive_source'
                               - (case when not $2 and flags->'archive_source' = 'true'::jsonb
                                  then 'reviewed_ingest' else '' end)
                             where id = $1",
                        )
                        .bind(r.id)
                        .bind(reviewed)
                        .execute(&mut *conn)
                        .await?;
                    }
                    let mut payload = json!({
                        "document_id": r.id.to_string(),
                        "profile_id": profile_id.to_string(),
                        "household_id": household_id.to_string(),
                    });
                    let mut key = format!("import.pdf:{}", r.id);
                    if r.reactivated || again {
                        // An earlier extraction run may be done; import it again.
                        payload["force"] = json!(true);
                    }
                    if r.reactivated {
                        key = format!("{key}:reupload:{}", token_hex(4));
                    }
                    let id = enqueue(&mut *conn, "import.pdf", &payload, EnqueueOptions::dedupe(&key)).await?;
                    if again && id.is_none() {
                        // as in `arrive`: an import of this file is queued or running
                        item.insert("duplicate".into(), json!(true));
                    } else {
                        item.insert("job_id".into(), job_id_json(id));
                    }
                }
            }
            _ => {
                let job = job_kind(kind).ok_or_else(|| Error::Upload(format!("{}: no importer", f.filename)))?;
                let mut payload = json!({
                    "profile_id": profile_id.to_string(),
                    "household_id": household_id.to_string(),
                    "blob_sha256": f.sha256,
                    "filename": f.filename,
                });
                if reviewed {
                    payload["reviewed_ingest"] = json!(true);
                    if job == "import.fhir_bundle" {
                        // An unbound reviewed job checks the file before publishing its document.
                        payload["document_id"] = Value::Null;
                    }
                }
                if *kind == "fhir_ndjson" {
                    payload["format"] = json!("ndjson");
                }
                let mut key = format!("{job}:{profile_id}:{}", f.sha256);
                if job == "import.cgm_csv"
                    && let Some(z) = zone
                {
                    payload["timezone"] = json!(z);
                    // a request to read the file again in this zone: its own job, even while the job
                    // of the first sending is still queued or running
                    if matches!(policy, IntakePolicy::RereadZone) {
                        payload["timezone_reread"] = json!(true);
                        key = format!("{key}:{z}:reread");
                    } else {
                        key = format!("{key}:{z}");
                    }
                }
                if *kind == "genome_facts" {
                    let attached: Map<String, Value> = kinds
                        .iter()
                        .filter(|(_, k)| matches!(*k, "vcf" | "tbi"))
                        .map(|(g, _)| (g.filename.clone(), json!(g.sha256)))
                        .collect();
                    payload["files"] = Value::Object(attached);
                }
                if job == "import.fhir_bundle"
                    && let IntakePolicy::Reviewed { existing, .. } = policy
                {
                    // Bind a known document. For new bytes the worker publishes the document
                    // only after the FHIR import has checked it for sensitive content.
                    payload["document_id"] = json!(existing);
                    if existing.is_some() {
                        // This approval is an explicit re-upload and may restore a document
                        // that was already retracted when the reviewer approved it.
                        let mime = if *kind == "fhir_ndjson" {
                            "application/fhir+ndjson"
                        } else {
                            "application/fhir+json"
                        };
                        let doc = create_document(
                            &mut *conn,
                            &NewDocument {
                                filename: Some(&f.filename),
                                channel: "fhir",
                                doc_type: Some("other"),
                                ..NewDocument::upload(household_id, Some(profile_id), &f.sha256, mime, f.size)
                            },
                        )
                        .await?;
                        item.insert("document_id".into(), json!(doc.id));
                    }
                }
                let id = enqueue(&mut *conn, job, &payload, EnqueueOptions::dedupe(&key)).await?;
                let id = if reviewed && id.is_none() {
                    // A running worker may already have skipped a retracted document.
                    let retained = sqlx::query_scalar(
                        "select id from job where dedupe_key = $1 and kind = $2
                         and state = 'queued' and payload->'reviewed_ingest' = 'true'::jsonb
                         and payload->'document_id' is not distinct from $3::jsonb for share",
                    )
                    .bind(&key)
                    .bind(job)
                    .bind(payload.get("document_id"))
                    .fetch_optional(&mut *conn)
                    .await?;
                    Some(retained.ok_or_else(|| {
                        Error::Review("A matching import could not be reused for review. Try approving again.".into())
                    })?)
                } else {
                    id
                };
                item.insert("job_id".into(), job_id_json(id));
            }
        }
        items.push(Value::Object(item));
    }
    Ok(json!({ "items": items }))
}

/// Why an upload with `kind` among its files cannot be imported, if it cannot.
fn refusal(filename: &str, kind: UploadKind, has_facts: bool) -> Result<()> {
    let why = match kind {
        "unknown" => "not a PDF, image, Apple Health export, FHIR bundle or genome facts file",
        "zip_directory_limit" => "this ZIP holds too many files to import",
        "broken_zip" => "this ZIP could not be read; it may be incomplete",
        "vcf" | "tbi" if !has_facts => {
            return Err(Error::Upload(format!(
                "{filename}: {}",
                crate::genome_raw::lone_vcf_refusal()
            )));
        }
        crate::genome_raw::CHIP | crate::genome_raw::READS | crate::genome_raw::VCF_TEXT => {
            let why = crate::genome_raw::refusal(kind).unwrap_or_default();
            return Err(Error::Upload(format!("{filename}: {why}")));
        }
        "vcf" | "tbi" | "pdf" | "image" => return Ok(()),
        // archive sidecars and support files are filed as documents, with no import job
        crate::archive::FORMAT | "archive_support" => return Ok(()),
        _ if job_kind(kind).is_none() => "no importer",
        _ => return Ok(()),
    };
    Err(Error::Upload(format!("{filename}: {why}")))
}

/// Keep extracted candidates in review even on retries, OCR passes and moves.
pub async fn mark_reviewed_ingest(conn: &mut PgConnection, document_id: Uuid) -> Result<()> {
    sqlx::query("update document set flags = flags || jsonb_build_object('reviewed_ingest', true) where id = $1")
        .bind(document_id)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn reviewed_ingest(conn: &mut PgConnection, document_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select coalesce(flags->'reviewed_ingest' = 'true'::jsonb, false) from document where id = $1",
    )
    .bind(document_id)
    .fetch_one(conn)
    .await?)
}

/// The routing allowance preserves the candidate's confidence and checks for human review.
pub fn extraction_allowance(reviewed: bool, allowance: &str) -> &str {
    if reviewed { "agent" } else { allowance }
}

/// The rule of `document_is_sensitive` as a SQL boolean over `doc` (a bind like `$1` or a column
/// like `d.id`), for queries that must leave sensitive documents out. The rule lives once, in the
/// SQL function `oh_document_is_sensitive` (migration 1394, with the health log since 1799 and
/// cycle records since 1800, pregnancy episodes since 1801, the results the document is only linked to
/// since 1910, and the later versions of every record since 1914), because the shared family views use it
/// too: a fact table row, a result stored from another copy, a cycle entry/interval, or a health log
/// record (with the labels of the course it links), a held review row (an observation, a record or a
/// relative, or a held change to a sensitive health log record), a medication label, the document's
/// `unprojected`/`sensitive` flags, or a family source observation it holds.
/// A held raw resource (`payload->'resource'`) is not read: the importer counts every labelled or
/// restricted entry of a file into the `sensitive` flag before any entry routes.
pub fn sensitive_document_sql(doc: &str) -> String {
    format!("oh_document_is_sensitive({doc})")
}

/// True when any value read from this document is sensitive (mental health, reproductive, sexual
/// health), whatever its status: the original file and its page text still hold it. A result stored from
/// another copy of the report and linked to this one counts the same (issue 614), and so does a record
/// of which only a later version is sensitive, wherever that version came from (issue 619). Held review
/// rows count too: an observation, a record or a relative. So does a connector's bundle that holds
/// resources OwnHealth does not project (`flags.unprojected`, written by the FHIR pull): nothing
/// read them for sensitivity, so the file fails closed. A bundle the pull read a sensitive resource
/// in is `flags.sensitive`, even when the ledger or the dedupe imported nothing from it. Without
/// read:sensitive the file, the page renders and the words stay closed.
pub async fn document_is_sensitive(conn: &mut PgConnection, document_id: Uuid) -> Result<bool> {
    let sql = format!("select {}", sensitive_document_sql("$1::uuid"));
    let v: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(document_id)
        .fetch_one(conn)
        .await?;
    Ok(v.unwrap_or(false))
}

const DOCUMENT_TYPE_SCOPES: [(&str, &[&str]); 4] = [
    ("read:wearables", &[WEARABLES_DOC_TYPE, "cgm", "apple_health"]),
    ("read:labs", &["lab_report", "lab"]),
    ("read:genome", &["genomics", "genome", "vcf"]),
    (crate::access::CYCLE_DATA, &[CYCLE_DOC_TYPE]),
];

/// The scope a document needs, by its type. A cycle CSV original ([`CYCLE_DOC_TYPE`]) needs the read
/// key [`crate::access::CYCLE_DATA`], which `Permission::has` understands, so a reader that checks the
/// scope of a document leaves it out without read:records and read:sensitive from one grant. Any
/// other document whose flags hold a CGM import (`cgm`) holds every reading of the export, so it
/// needs read:wearables whatever its type. [`scope_sql`] is the same rule in SQL.
pub fn scope_for(doc_type: Option<&str>, cgm: bool) -> &'static str {
    if doc_type == Some(CYCLE_DOC_TYPE) {
        return crate::access::CYCLE_DATA;
    }
    if cgm {
        return "read:wearables";
    }
    DOCUMENT_TYPE_SCOPES
        .iter()
        .find(|(_, types)| types.contains(&doc_type.unwrap_or_default()))
        .map_or("read:records", |(scope, _)| *scope)
}

/// A document of `scope` does not show that it exists to `perm`: a cycle CSV original without its
/// required scope. Every documents route and tool asks this before anything else it could answer
/// differently (a role, a scope, a page rule, a destination), so a hidden document answers as a
/// missing one does.
pub fn hides_existence(scope: &str, perm: &crate::access::Permission) -> bool {
    scope == crate::access::CYCLE_DATA && !perm.has(scope)
}

/// The same scope classification as [`scope_for`], over the document alias `d`.
pub fn scope_sql() -> String {
    use std::fmt::Write;
    let cycle = crate::access::CYCLE_DATA;
    let mut sql =
        format!("case when d.doc_type = '{CYCLE_DOC_TYPE}' then '{cycle}' when {CGM_SQL} then 'read:wearables'");
    for (scope, types) in DOCUMENT_TYPE_SCOPES {
        let types = types.join("', '");
        let _ = write!(sql, " when d.doc_type in ('{types}') then '{scope}'");
    }
    sql.push_str(" else 'read:records' end");
    sql
}

/// [`scope_for`]'s `cgm` as a SQL boolean over the document alias `d`.
pub const CGM_SQL: &str = "coalesce(d.flags ? 'cgm_csv', false)";

/// The profile document `document_id` is on now (None: no profile) and the scope it needs
/// ([`scope_for`]); None when there is no such document.
pub async fn document_profile_scope(
    conn: &mut PgConnection,
    document_id: Uuid,
) -> Result<Option<(Option<Uuid>, &'static str)>> {
    let row: Option<(Option<Uuid>, Option<String>, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select d.profile_id, d.doc_type, {CGM_SQL} from document d where d.id = $1"
    )))
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|(profile, doc_type, cgm)| (profile, scope_for(doc_type.as_deref(), cgm))))
}

/// The scope document `document_id` needs ([`scope_for`]); None when there is no such document.
pub async fn document_scope(conn: &mut PgConnection, document_id: Uuid) -> Result<Option<&'static str>> {
    Ok(document_profile_scope(conn, document_id).await?.map(|(_, scope)| scope))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenomeDocumentRefusal {
    Scope(Vec<&'static str>),
    Minor,
    Consent,
}

impl GenomeDocumentRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Scope(_) => "insufficient_scope",
            Self::Minor => "minor_rule",
            Self::Consent => "consent_required",
        }
    }
}

/// Original genome files can carry raw genotypes and findings that filtered views withhold.
/// The required scopes must come from the ordinary grant, even during emergency access.
pub fn genome_document_refusal(
    perm: &crate::access::Permission,
    consent: bool,
    is_minor: bool,
) -> Option<GenomeDocumentRefusal> {
    let missing: Vec<_> = ["read:genome", "read:genome_raw", "read:sensitive"]
        .into_iter()
        .filter(|scope| !perm.own_scopes.contains(*scope))
        .collect();
    if !missing.is_empty() {
        Some(GenomeDocumentRefusal::Scope(missing))
    } else if is_minor {
        Some(GenomeDocumentRefusal::Minor)
    } else if !consent {
        Some(GenomeDocumentRefusal::Consent)
    } else {
        None
    }
}

pub async fn http_genome_document_refusal(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
) -> Result<Option<GenomeDocumentRefusal>> {
    use crate::access::{majority, today};

    let age_of_majority = majority(conn, perm.profile.household_id).await?;
    Ok(genome_document_refusal(
        perm,
        perm.genome_switch(),
        perm.profile.is_minor(today(), age_of_majority),
    ))
}

pub async fn may_read_genome_document(conn: &mut PgConnection, perm: &crate::access::Permission) -> Result<bool> {
    Ok(http_genome_document_refusal(conn, perm).await?.is_none())
}

/// Whether the document is on the permitted profile and the caller is authorized to read its
/// contents. Genome downloads also check for a fresh step-up at the HTTP route.
/// A review item that only points at its document (a pull's `fhir_unmapped_summary`) uses this check
/// so it stays hidden from the original profile after a document move.
pub async fn file_opens(conn: &mut PgConnection, perm: &crate::access::Permission, document_id: Uuid) -> Result<bool> {
    Ok(files_open(conn, perm, &[document_id]).await?.contains(&document_id))
}

/// [`file_opens`], also for a file that is on another profile the caller reaches. There their own grant decides:
/// emergency access to that profile opens nothing here.
pub async fn file_opens_anywhere(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    document_id: Uuid,
) -> Result<bool> {
    let owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(document_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
    let Some(owner) = owner else {
        return Ok(false);
    };
    if owner == perm.profile.id {
        return file_opens(conn, perm, document_id).await;
    }
    match crate::access::effective_permission(&mut *conn, &perm.principal, owner).await {
        Ok(there) => file_opens(conn, &there.own_only(), document_id).await,
        Err(Error::AccessDenied { .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether an entry that `document_id` brought can be the version before one that the caller approves. For an entry on
/// file: [`file_opens`]. For a `withdrawn` one also when its file is on another profile now, because the entry itself
/// stayed here. Then the caller needs the scope of the file's type, and `read:sensitive` with it for a sensitive file,
/// as before the file moved. A refusal is the answer of an entry that does not exist.
pub async fn earlier_file_allows(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    document_id: Uuid,
    withdrawn: bool,
) -> Result<bool> {
    if file_opens(&mut *conn, perm, document_id).await? {
        return Ok(true);
    }
    if !withdrawn {
        return Ok(false);
    }
    let Some((profile, scope)) = document_profile_scope(&mut *conn, document_id).await? else {
        return Ok(false);
    };
    if profile == Some(perm.profile.id) || !perm.has(scope) {
        return Ok(false);
    }
    Ok(perm.may_read_sensitive(scope) || !document_is_sensitive(conn, document_id).await?)
}

/// Among these documents, the ones the caller can open under the file route's permission rule.
pub async fn files_open(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    document_ids: &[Uuid],
) -> Result<BTreeSet<Uuid>> {
    if document_ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let rows: Vec<(Uuid, Option<String>, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select d.id, d.doc_type, {CGM_SQL} from document d where d.id = any($1) and d.profile_id = $2"
    )))
    .bind(document_ids)
    .bind(perm.profile.id)
    .fetch_all(&mut *conn)
    .await?;
    let mut allowed_by_scope: Vec<_> = rows
        .into_iter()
        .filter_map(|(id, doc_type, cgm)| {
            let scope = scope_for(doc_type.as_deref(), cgm);
            perm.has(scope).then_some((id, scope))
        })
        .collect();
    if allowed_by_scope.iter().any(|&(_, scope)| scope == "read:genome")
        && !may_read_genome_document(conn, perm).await?
    {
        allowed_by_scope.retain(|&(_, scope)| scope != "read:genome");
    }
    let check_sensitive: Vec<_> = allowed_by_scope
        .iter()
        .filter_map(|&(id, scope)| (!perm.may_read_sensitive(scope)).then_some(id))
        .collect();
    let blocked: BTreeSet<Uuid> = if check_sensitive.is_empty() {
        BTreeSet::new()
    } else {
        let sensitive = sensitive_document_sql("d.id");
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select d.id from document d where d.id = any($1) and {sensitive}"
        )))
        .bind(&check_sensitive)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect()
    };
    Ok(allowed_by_scope
        .into_iter()
        .filter_map(|(id, scope)| {
            if blocked.contains(&id) {
                return None;
            }
            perm.record_read(&[scope]);
            Some(id)
        })
        .collect())
}

/// The first 12 digits of each digest that a source's `import_ref` holds. An import without an id of its own is
/// keyed by them (`doc-<12 digits>`), and an archive by its whole digest.
pub fn digest_starts(reference: &str) -> impl Iterator<Item = &str> {
    reference
        .split(|c: char| !c.is_ascii_hexdigit())
        .filter_map(|part| part.get(..12))
}

/// What an import is named after when its file has no id of its own: the start of a digest. Every such name is made by
/// [`DigestKey::of`], so [`names_file_digest`] knows it. `tests/digest_names.rs` finds one that is made elsewhere.
#[derive(Debug, Clone, Copy)]
pub enum DigestKey {
    AppleHealth,
    Ccda,
    File,
    HealthCard,
    HealthLink,
    /// The entries of one pull from a SMART on FHIR server.
    Pulled,
}

impl DigestKey {
    pub const ALL: [DigestKey; 6] = [
        DigestKey::AppleHealth,
        DigestKey::Ccda,
        DigestKey::File,
        DigestKey::HealthCard,
        DigestKey::HealthLink,
        DigestKey::Pulled,
    ];

    /// The word before the digits, and how many digits follow.
    fn form(self) -> (&'static str, usize) {
        match self {
            DigestKey::AppleHealth => ("apple-", 12),
            DigestKey::Ccda => ("ccda-", 12),
            DigestKey::File => ("doc-", 12),
            DigestKey::HealthCard => ("shc-", 16),
            DigestKey::HealthLink => ("shl-", 16),
            DigestKey::Pulled => ("smart-", 16),
        }
    }

    /// The name that an import takes from `digest`, in hex.
    pub fn of(self, digest: &str) -> String {
        let (word, digits) = self.form();
        let name = format!("{word}{}", digest.get(..digits).unwrap_or(digest));
        debug_assert!(names_file_digest(&name), "a form that the rule does not know: {name}");
        name
    }

    fn names(self, reference: &str) -> bool {
        let (word, digits) = self.form();
        let start = reference.strip_prefix(word).and_then(|rest| rest.get(..digits));
        start.is_some_and(|start| start.bytes().all(|b| b.is_ascii_hexdigit()))
    }
}

/// Whether a reference names a file by a digest: as [`DigestKey`] does, or with the whole digest. A review card shows
/// such a name to nobody, and a source only to who may open the file (#599).
pub fn names_file_digest(reference: &str) -> bool {
    DigestKey::ALL.iter().any(|key| key.names(reference))
        || reference
            .split(|c: char| !c.is_ascii_hexdigit())
            .any(|part| part.len() == 64)
}

/// Take the names made of a digest out of the payload of a review item: a held fact repeats the key of its import. No
/// reader gets them, on the card or in the ZIP (#599). The stored item keeps them.
pub fn without_digest_names(payload: &mut Value) {
    for place in ["/src/import_ref", "/src/fhir_bundle_key", "/observation/report_key"] {
        if let Some(name) = payload.pointer_mut(place)
            && name.as_str().is_some_and(names_file_digest)
        {
            *name = Value::Null;
        }
    }
}

/// The digest of the manifest of a clinical archive, when a reference names one. The source beside it cites a page of a
/// PDF. The manifest is a file of its own and can move alone, so that PDF says nothing of this name (#633).
pub fn manifest_digest(reference: &str) -> Option<&str> {
    let digest = reference.strip_prefix("archive:")?.split('#').next()?;
    (digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())).then_some(digest)
}

/// What a file's digest is compared with to know whether `reference` names that file: the whole digest of a manifest,
/// else each of [`digest_starts`].
pub fn named_digests(reference: &str) -> Vec<&str> {
    match manifest_digest(reference) {
        Some(digest) => vec![digest],
        None => digest_starts(reference).collect(),
    }
}

/// Whether an open file of the person has a digest that `reference` names. Only then does such a name show in a source
/// without a file of its own, and that of a manifest in any source (#633).
pub async fn names_open_file(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    reference: &str,
) -> Result<bool> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select d.id from document d, encode(d.blob_sha256, 'hex') digest \
         where d.profile_id = $1 and (digest = any($2) or left(digest, 12) = any($2))",
    )
    .bind(perm.profile.id)
    .bind(named_digests(reference))
    .fetch_all(&mut *conn)
    .await?;
    Ok(!files_open(conn, perm, &ids).await?.is_empty())
}

/// The flags that a device archive leaves on the document of its readings. The archive itself is deleted, and the flag
/// keeps its digest under [`ARCHIVE_DIGEST`]. The result of its import job holds the same objects.
pub const DEVICE_ARCHIVES: [&str; 3] = ["garmin", "strava", "fitbit_takeout"];

/// The key of an archive's digest in the objects of [`DEVICE_ARCHIVES`].
pub const ARCHIVE_DIGEST: &str = "archive_sha256";

/// Take the digests of device archives out of a document's flags, or out of the result of an import job.
pub fn without_archive_digests(flags: &mut Value) {
    for archive in DEVICE_ARCHIVES {
        if let Some(details) = flags.get_mut(archive).and_then(Value::as_object_mut) {
            details.shift_remove(ARCHIVE_DIGEST);
        }
    }
}

/// The digests of the device archives whose readings the person has now, each with the document of those readings.
pub async fn archive_digests(conn: &mut PgConnection, profile: Uuid) -> Result<Vec<(Uuid, String)>> {
    Ok(sqlx::query_as(
        "select d.id, d.flags -> a.flag ->> $3::text from document d cross join unnest($2::text[]) a(flag) \
         where d.profile_id = $1 and (d.flags -> a.flag ->> $3::text) is not null",
    )
    .bind(profile)
    .bind(&DEVICE_ARCHIVES[..])
    .bind(ARCHIVE_DIGEST)
    .fetch_all(conn)
    .await?)
}

/// The digests that the log may show of one person's uploads. An entry names an upload by the digests of its files,
/// and a digest says as much of a file as its size (#599). A digest shows only while a file of this person backs it
/// and the reader may open that file. Any other one is empty for everyone: that of a file which moved to another
/// person, and that of a file which became no document (#633). The app and the ZIP decide by this one rule.
#[derive(Debug, Default)]
pub struct UploadDigests {
    open: BTreeSet<String>,
}

impl UploadDigests {
    /// `files`: the digests of the person's documents, each with whether the reader may open it, and those of
    /// [`archive_digests`], each with whether the reader may open its readings and manages the profile.
    /// `opens_genome`: whether they may open a genome file, by the rule of the file route.
    pub async fn load(
        conn: &mut PgConnection,
        profile: Uuid,
        files: impl IntoIterator<Item = (String, bool)>,
        opens_genome: bool,
    ) -> Result<UploadDigests> {
        // the same bytes can be two documents: whoever opens one of them knows the digest
        let mut open: BTreeSet<String> = files
            .into_iter()
            .filter_map(|(digest, opens)| opens.then_some(digest))
            .collect();
        // An import job names its files from the moment they are sent, and stays when the import fails. So it closes
        // their digests to who may not open a genome file, also when the same bytes are an open document. It opens
        // none: a file that was refused is not stored here. A dataset holds its files, and opens them too.
        let genome: Vec<(String, bool)> = sqlx::query_as(
            "with jobs as (select payload from job where kind = 'import.genome_facts' and payload->>'profile_id' = ($1::uuid)::text)
             select payload->>'blob_sha256', false from jobs where payload->>'blob_sha256' is not null
             union select f.value, false from jobs, jsonb_each_text(
                 case when jsonb_typeof(payload->'files') = 'object' then payload->'files' end) f
                 where f.value is not null
             union select encode(b, 'hex'), true from genome_dataset, unnest(array[facts_sha256, facts_blob, vcf_blob, tbi_blob,
                 coverage_blob, gvcf_blob, gvcf_tbi_blob, sites_blob, sites_tbi_blob]) b
                 where profile_id = $1 and b is not null",
        )
        .bind(profile)
        .fetch_all(conn)
        .await?;
        for (digest, stored) in genome {
            if !opens_genome {
                open.remove(&digest);
            } else if stored {
                open.insert(digest);
            }
        }
        Ok(UploadDigests { open })
    }

    pub fn shows(&self, digest: &str) -> bool {
        self.open.contains(digest)
    }
}

/// What the log may show `perm` of these digests: [`UploadDigests`] for a reader in the app.
pub async fn upload_digests(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    digests: &[String],
) -> Result<UploadDigests> {
    let files: Vec<(Uuid, String)> = sqlx::query_as(
        "select id, encode(blob_sha256, 'hex') from document \
         where profile_id = $1 and encode(blob_sha256, 'hex') = any($2)",
    )
    .bind(perm.profile.id)
    .bind(digests)
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<Uuid> = files.iter().map(|(id, _)| *id).collect();
    let open = files_open(&mut *conn, perm, &ids).await?;
    let mut files: Vec<(String, bool)> = files
        .into_iter()
        .map(|(id, digest)| (digest, open.contains(&id)))
        .collect();
    if perm.can_manage() {
        let mut archives = archive_digests(&mut *conn, perm.profile.id).await?;
        archives.retain(|(_, digest)| digests.contains(digest));
        let ids: Vec<Uuid> = archives.iter().map(|(id, _)| *id).collect();
        // emergency access opens the readings, and says nothing of the archive
        let open = files_open(&mut *conn, &perm.own_only(), &ids).await?;
        files.extend(archives.into_iter().map(|(id, digest)| (digest, open.contains(&id))));
    }
    let opens_genome = may_read_genome_document(&mut *conn, perm).await?;
    UploadDigests::load(conn, perm.profile.id, files, opens_genome).await
}

/// The correctable metadata and the row revision used for optimistic locking.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct DocumentMetadata {
    pub profile_id: Uuid,
    pub revision: Uuid,
    pub title: Option<String>,
    pub report_date: Option<chrono::NaiveDate>,
}

#[derive(Debug, Default)]
pub struct MetadataPatch {
    /// None keeps the stored value. Some(None) clears it.
    pub title: Option<Option<String>>,
    pub report_date: Option<Option<chrono::NaiveDate>>,
}

#[derive(sqlx::FromRow)]
struct MetadataTarget {
    revision: Uuid,
    doc_type: Option<String>,
    cgm: bool,
    status: String,
}

/// Resolve a target for a mutation using the actor's own grant. Keep scope, sensitivity and
/// profile ownership ahead of version and lifecycle errors.
pub async fn document_change_permission(
    conn: &mut PgConnection,
    principal: &crate::access::Principal,
    profile_id: Uuid,
    document_id: Uuid,
    action: &str,
    expected: Option<Uuid>,
) -> Result<crate::access::Permission> {
    let unknown = || crate::Error::NotFound("Unknown document.".into());
    let permission = crate::access::lock_own_permission(conn, principal, profile_id)
        .await
        .map_err(|error| {
            if matches!(error, crate::Error::AccessDenied { .. }) {
                unknown()
            } else {
                error
            }
        })?;
    if !permission.can(action) {
        return Err(unknown());
    }
    // Only a document of the profile: a row of another profile is not locked.
    let owned: Option<Uuid> = sqlx::query_scalar("select id from document where id = $1 and profile_id = $2")
        .bind(document_id)
        .bind(profile_id)
        .fetch_optional(&mut *conn)
        .await?;
    if owned.is_none() {
        return Err(unknown());
    }
    crate::lock_set::LockSet::new()
        .document(document_id, crate::lock_set::RowMode::Update)
        .acquire(&mut *conn)
        .await?;
    let target = sqlx::query_as::<_, MetadataTarget>(
        "select revision, doc_type, flags ? 'cgm_csv' as cgm, status
         from document where id = $1 and profile_id = $2",
    )
    .bind(document_id)
    .bind(profile_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(unknown)?;
    let scope = match target.doc_type.as_deref() {
        Some("genomics") => "read:genome",
        kind => scope_for(kind, target.cgm),
    };
    if !permission.has(scope) {
        return Err(unknown());
    }
    if document_is_sensitive(conn, document_id).await? {
        if !permission.may_read_sensitive(scope) {
            return Err(unknown());
        }
        if scope == "read:genome" && principal.token_id.is_some() {
            let majority = crate::access::majority(conn, permission.profile.household_id).await?;
            if !permission.profile.genome_sensitive_agents
                || permission.profile.is_minor(crate::access::today(), majority)
            {
                return Err(unknown());
            }
        }
    }
    if expected.is_some_and(|revision| revision != target.revision) {
        return Err(crate::Error::Lifecycle(
            "The document changed after it was selected.".into(),
        ));
    }
    if target.status != "active" {
        return Err(crate::Error::Lifecycle("The document is already retracted.".into()));
    }
    Ok(permission)
}

/// Correct only the title or report date, keeping the source document and extraction timestamps.
pub async fn correct_metadata(
    conn: &mut PgConnection,
    principal: &crate::access::Principal,
    profile_id: Uuid,
    document_id: Uuid,
    expected: Uuid,
    patch: &MetadataPatch,
    reason: &str,
) -> Result<DocumentMetadata> {
    document_change_permission(conn, principal, profile_id, document_id, "write", Some(expected)).await?;
    if patch.title.is_none() && patch.report_date.is_none() {
        return Err(crate::Error::Invalid(
            "Supply a title or report date to correct.".into(),
        ));
    }
    let reason = document_reason(reason)?;
    let title = patch.title.as_ref().and_then(|title| title.as_deref()).map(str::trim);
    if title.is_some_and(|title| title.is_empty() || title.chars().count() > 500 || title.contains('\0')) {
        return Err(crate::Error::Invalid(
            "The title must be between 1 and 500 characters.".into(),
        ));
    }
    let metadata = sqlx::query_as(
        "update document set title = case when $2 then $3 else title end,
                             report_date = case when $4 then $5 else report_date end
         where id = $1 returning profile_id, revision, title, report_date",
    )
    .bind(document_id)
    .bind(patch.title.is_some())
    .bind(title)
    .bind(patch.report_date.is_some())
    .bind(patch.report_date.flatten())
    .fetch_one(&mut *conn)
    .await?;

    // Keep the reason with provenance. Audit records only opaque references.
    let src = crate::provenance::create_src(
        conn,
        &crate::provenance::SrcIn {
            profile_id: Some(profile_id),
            document_id: Some(document_id),
            actor_kind: principal.actor_kind().into(),
            actor_id: principal.user_id,
            import_ref: Some(format!("document_revision:{expected}")),
            label: Some(reason.into()),
            ..crate::provenance::SrcIn::new("manual")
        },
    )
    .await?;
    let mut event = crate::audit::AuditEvent::new(principal.actor_kind(), "ui", "document_metadata_correct");
    event.profile_id = Some(profile_id);
    event.actor_id = principal.user_id;
    event.token_id = principal.token_id;
    event.resource_type = Some("document".into());
    event.resource_ids = Some(vec![document_id.to_string()]);
    event.src_ids = Some(vec![src]);
    crate::audit::write_audit(conn, &event).await?;
    Ok(metadata)
}

pub fn document_reason(reason: &str) -> Result<&str> {
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > 500 || reason.contains('\0') {
        return Err(crate::Error::Invalid(
            "Supply a reason between 1 and 500 characters.".into(),
        ));
    }
    Ok(reason)
}

/// The blobs of a document that moved, and the owner they were stored for before.
/// `ownhealth_auth::household::drop_moved_copies` removes that owner's copies once the move commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub from: BlobOwner,
    pub shas: Vec<String>,
}

/// The job that removes a moved document's copies under the profile it left. [`rekey_document`] queues
/// it in the move's transaction, so a crash or an error after the commit leaves it to a retry.
pub const DROP_MOVED_JOB: &str = "blobs.drop_moved";

/// The raw files of the live inbox rows whose owner resolves through document `document_id` (the row
/// links it, or its released mail released it), with the owner `blobs::BLOB_COLUMNS` resolves for each row
/// while the document is on `profile`: `(source_id, external_id) -> (sha256 hex, owner)`.
async fn inbox_raw_owners(
    conn: &mut PgConnection,
    document_id: Uuid,
    profile: Option<Uuid>,
) -> Result<BTreeMap<(Uuid, String), (String, Option<Uuid>)>> {
    let Some(crate::blobs::BlobColumns { owner, live, .. }) =
        crate::blobs::BLOB_COLUMNS.iter().find(|c| c.table == "source_item")
    else {
        return Err(Error::Other(anyhow::anyhow!(
            "blobs::BLOB_COLUMNS lists no source_item"
        )));
    };
    // the CTE stands in for the document table in the owner expression, with this document on `profile`
    let sql = format!(
        "with document as not materialized (select id, case when id = $1 then $2::uuid else profile_id end \
         as profile_id from document) \
         select source_id, external_id, encode(blob_sha256, 'hex'), ({owner})::uuid from source_item \
         where blob_sha256 is not null and ({live}) and (document_id = $1 or quarantine_id in \
         (select id from quarantine_item where $1 = any(released_document_ids)))"
    );
    let rows: Vec<(Uuid, String, String, Option<Uuid>)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(document_id)
        .bind(profile)
        .fetch_all(conn)
        .await?;
    Ok(rows.into_iter().map(|(s, e, sha, o)| ((s, e), (sha, o))).collect())
}

/// One copy a move makes: the hash, the owners to read it from in order, the owner to store it for,
/// and what it is.
type MoveCopy = (String, Vec<BlobOwner>, BlobOwner, &'static str);

/// What a move of `document_id` from `from` to `to` copies: every blob of the document, and the raw file
/// of each live inbox row whose owner changes with the move. Read under the mail-move locks of the
/// document's released mails, the rows' owners cannot change before the move commits.
async fn move_copies(
    conn: &mut PgConnection,
    document_id: Uuid,
    from: Option<Uuid>,
    to: Option<Uuid>,
) -> Result<Vec<MoveCopy>> {
    let old = BlobOwner::of_document(from, document_id);
    let files: Vec<String> = sqlx::query_scalar(
        "select distinct encode(h, 'hex') from (select blob_sha256 as h from document where id = $1 \
         union all select words_blob from document_page where document_id = $1 \
         union all select image_blob from document_page where document_id = $1 \
         union all select words_blob from ocr_run where document_id = $1) x where h is not null",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    let new = BlobOwner::of_document(to, document_id);
    let mut copies: Vec<MoveCopy> = files.into_iter().map(|sha| (sha, vec![old], new, "a blob")).collect();
    let before = inbox_raw_owners(&mut *conn, document_id, from).await?;
    for (row, (sha, after)) in inbox_raw_owners(&mut *conn, document_id, to).await? {
        let was = before.get(&row).and_then(|(_, owner)| *owner);
        // no profile reads it after the move, or the same one as before
        let Some(after) = after.filter(|p| was != Some(*p)) else {
            continue;
        };
        let read_from = was.map(BlobOwner::Profile).into_iter().chain([old]).collect();
        copies.push((sha, read_from, BlobOwner::Profile(after), "an inbox item's raw file"));
    }
    Ok(copies)
}

/// The released mails whose inbox rows' owners depend on where `document_id` is.
async fn released_mails(conn: &mut PgConnection, document_id: Uuid) -> Result<Vec<Uuid>> {
    Ok(
        sqlx::query_scalar("select id from quarantine_item where $1 = any(released_document_ids) order by id")
            .bind(document_id)
            .fetch_all(conn)
            .await?,
    )
}

/// The locks a move of `document_id` from `from` to `to` takes before the document row, added to `set`:
/// the mail-move lock of each released mail of the document, so moves of documents that share a mail
/// run one at a time and each reads where the others left the mail's documents, and the shared blob lock
/// of each copy the move stores for a profile. A removal an earlier move queued for a copy this move
/// reuses takes that blob lock exclusively, so it waits for this move to end and then sees its rows.
pub(crate) async fn add_move_locks(
    conn: &mut PgConnection,
    document_id: Uuid,
    from: Option<Uuid>,
    to: Option<Uuid>,
    set: &mut LockSet,
) -> Result<()> {
    if from == to {
        return Ok(());
    }
    let copies = move_copies(&mut *conn, document_id, from, to).await?;
    add_copy_locks(&mut *conn, document_id, &copies, set).await
}

/// [`add_move_locks`] for the copies a move will make, read once: the move checks and makes the same list.
async fn add_copy_locks(
    conn: &mut PgConnection,
    document_id: Uuid,
    copies: &[MoveCopy],
    set: &mut LockSet,
) -> Result<()> {
    for mail in released_mails(&mut *conn, document_id).await? {
        set.mail(mail);
    }
    for (sha, _, owner, _) in copies {
        if let BlobOwner::Profile(profile) = owner {
            set.blob(*profile, sha, BlobMode::Shared);
        }
    }
    Ok(())
}

/// After document `document_id` moved from profile `from` to `to` (`None`: no profile, where only a
/// document that had none stays; a move back there is refused): every blob of
/// the document (the file, its page layers and images, its OCR layers) is stored for `to` as well, so
/// the new profile's key opens them, and the removal of `from`'s copies is queued
/// ([`DROP_MOVED_JOB`]). The raw file of a live inbox row whose owner in `blobs::BLOB_COLUMNS` resolves
/// through the document and changes with the move is stored for the row's new owner, read from the
/// owner it had before, else as the document's files (`seal-legacy` reads a linked row so). A
/// document that had no profile was sealed under its own item key: that key
/// is shredded here, in the move's transaction. Run it in the transaction of the move, with `from` read
/// under the document's row lock, before the commit: the re-import the move queues reads them as `to`'s.
/// `locked` is the move's plan (`review_locks::lock_document_for_change` with `to` as destination): it
/// holds the mail-move and blob locks this needs, taken before the document row. A copy it does not
/// cover is refused rather than locked here, after the row, out of order.
pub async fn rekey_document(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    locked: &DocumentState,
    document_id: Uuid,
    from: Option<Uuid>,
    to: Option<Uuid>,
) -> Result<Moved> {
    let old = BlobOwner::of_document(from, document_id);
    if from == to {
        return Ok(Moved {
            from: old,
            shas: Vec::new(),
        });
    }
    // No route moves a filed document back to no profile: a move names its profile. Its item key went
    // when it was filed, and the removal of the item's folder that move queued would also take the
    // files a move back stored there, under the same item id. So the move back is refused.
    if from.is_some() && to.is_none() {
        return Err(Error::Invalid(
            "a document on a profile cannot move back to no profile".into(),
        ));
    }
    // One read of the copies: the locks checked here are the locks of the copies made below. Two reads
    // could differ, as a row committed between them (an OCR run, an inbox row) is seen by the second.
    let copies = move_copies(&mut *conn, document_id, from, to).await?;
    let mut wanted = LockSet::new();
    add_copy_locks(&mut *conn, document_id, &copies, &mut wanted).await?;
    if !locked.set.covers(&wanted) {
        return Err(Error::Lifecycle(format!(
            "the files of document {document_id} changed while its move held its locks"
        )));
    }
    let shas: Vec<String> = copies
        .iter()
        .map(|(sha, ..)| sha.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    // the copies land under the plan's claims of the destination's copies, taken before the row
    let claim = crate::blobs::Claim::of_held(&locked.held, copies.iter().map(|(sha, _, to, _)| (*to, sha.as_str())))?;
    let blobs = blobs.clone();
    let moved = tokio::task::spawn_blocking(move || {
        'copies: for (sha, read_from, to, what) in &copies {
            for from in read_from {
                match blobs.rekey_claimed(&claim, *from, *to, sha) {
                    Ok(_) => continue 'copies,
                    Err(BlobError::NotFound) => {}
                    Err(e) => return Err(Error::from(e)),
                }
            }
            // lost before the move: nothing to copy, and the read reports it as before
            tracing::warn!(%document_id, "{what} of a moved document is missing from the store");
        }
        Ok(Moved { from: old, shas })
    })
    .await
    .map_err(|e| Error::Other(anyhow::anyhow!("blob re-key task failed: {e}")))??;
    // the document had no profile: its own key goes in this transaction, after its files were read
    // (a key lookup waits on the row this takes). The stored key is gone once this commits. A process
    // that already holds the key in its keyring (`Keyring::dek_for` answers from its cache first) can
    // still open the item's copies until the drop job queued below removes them.
    if let BlobOwner::Pending(item) = moved.from {
        crate::keys::shred_pending(&mut *conn, &[item]).await?;
    }
    let owner = match moved.from {
        BlobOwner::Profile(p) => Some(json!({"profile_id": p})),
        BlobOwner::Pending(i) => Some(json!({"pending_id": i})),
        BlobOwner::Reference => None,
    };
    if let (Some(Value::Object(mut payload)), false) = (owner, moved.shas.is_empty()) {
        let household: Uuid = sqlx::query_scalar("select household_id from document where id = $1")
            .bind(document_id)
            .fetch_one(&mut *conn)
            .await?;
        // the household, so a retry that runs out of attempts shows in its review queue
        payload.insert("household_id".into(), json!(household));
        payload.insert("document_id".into(), json!(document_id));
        payload.insert("blobs".into(), json!(moved.shas));
        enqueue(
            &mut *conn,
            DROP_MOVED_JOB,
            &Value::Object(payload),
            EnqueueOptions::default(),
        )
        .await?;
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new import kind fails here until its documents have a mime of their own, or one that the same job reads.
    #[test]
    fn a_stored_document_is_read_again_by_the_import_that_stored_it() {
        for (kind, job) in IMPORTS {
            let mime = stored_mime(kind).unwrap_or_else(|| panic!("{kind}: no mime"));
            assert_eq!(stored_job(mime), Some(job), "{kind}, stored as {mime}");
        }
        for photo in ["scan.png", "scan.jpg", "scan.heic"] {
            let mime = crate::arrive::image_mime(photo);
            assert_eq!(stored_job(mime), Some("import.pdf"), "{photo}");
        }
        for none in [
            "application/octet-stream",
            "application/smart-health-card",
            "image/webp",
            "text/plain",
        ] {
            assert_eq!(stored_job(none), None, "{none}");
        }
    }

    #[test]
    fn only_a_reference_with_a_digest_names_a_file() {
        let digest = "0123456789ab".repeat(6)[..64].to_string();
        for key in DigestKey::ALL {
            let name = key.of(&digest);
            assert!(name.contains("0123456789ab"), "{name}");
            for named in [name.clone(), format!("{name}/DiagnosticReport/1")] {
                assert!(names_file_digest(&named), "{named}");
            }
            // one digit fewer is no such name
            assert!(!names_file_digest(&name[..name.len() - 1]), "{name}");
        }
        assert!(names_file_digest(&format!("archive:{digest}#L4")));
        assert_eq!(named_digests(&format!("archive:{digest}#L4")), [digest.as_str()]);
        assert_eq!(named_digests(&DigestKey::File.of(&digest)), [&digest[..12]]);
        assert_eq!(manifest_digest("archive:review:7"), None);
        for plain in [
            "bundle#1",
            "doc-1",
            "doc-0123456789xy/Observation/1",
            "urn:lab/Observation/0123456789ab",
            "Observation/01234567-89ab-4def-8123-0123456789ab",
            "labnorte:2026-09-14:0123456789abcdef",
        ] {
            assert!(!names_file_digest(plain), "{plain}");
        }
    }

    /// #450: a clinical archive's notes file that names a DNA vendor is kept as a supporting file; a
    /// real chip export in the same archive is still refused with its own reason.
    #[test]
    fn an_archive_notes_file_naming_a_vendor_is_supporting() {
        let notes = b"# MyHeritage report\n\nKit ordered in 2024. Results discussed at the visit.\n";
        let kind = upload_kind(
            "myheritage-notes.md",
            std::io::Cursor::new(notes.to_vec()),
            IntakePolicy::Archive,
        );
        assert_eq!(kind.ok(), Some("archive_support"));
        let chip = b"#AncestryDNA raw data download\nrsid\tchromosome\tposition\tallele1\tallele2\nrs100000001\t1\t10001\tA\tA\n";
        let kind = upload_kind("dna.txt", std::io::Cursor::new(chip.to_vec()), IntakePolicy::Archive);
        assert!(kind.is_err());
    }

    /// The SQL rule (`oh_document_is_sensitive`, as the last migration that defines it leaves it)
    /// reads every health log table through its sources: a dose read from a file keeps that file
    /// closed, for document access and the family views alike.
    #[test]
    fn the_sql_rule_reads_every_health_log_table() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../migrations");
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .expect("migrations")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "sql"))
            .collect();
        files.sort();
        let rule = files
            .iter()
            .rev()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .find_map(|sql| {
                let def = &sql[sql.find("function oh_document_is_sensitive(")?..];
                let body = &def[def.find("$$")? + 2..];
                Some(body[..body.find("$$")?].to_string())
            })
            .expect("the rule");
        for table in crate::health_log::tables() {
            assert!(
                rule.contains(&format!("from {table} f join src s on s.id = f.src_id")),
                "{table} is missing from oh_document_is_sensitive"
            );
        }
        for table in ["cycle_entry", "cycle_interval"] {
            assert!(
                rule.contains(&format!("from {table} f join src s on s.id = f.src_id")),
                "{table} is missing from oh_document_is_sensitive"
            );
        }
        assert!(
            rule.contains("from cycle_source_link l join src s on s.id = l.src_id"),
            "cycle_source_link is missing from oh_document_is_sensitive"
        );
        // a second copy of a report holds no result of its own (issue 614)
        for link in [
            "from observation_link l join observation o on o.id = l.observation_id\n               where l.document_id = doc",
            "from src s join observation_link l on l.src_id = s.id join observation o on o.id = l.observation_id\n               where s.document_id = doc",
        ] {
            assert!(
                rule.contains(link),
                "a linked result is missing from oh_document_is_sensitive: {link}"
            );
        }
    }

    /// An end record alone whose central directory is one byte over the upload budget.
    fn end_record_over_the_directory_budget() -> Vec<u8> {
        let mut end = b"PK\x05\x06".to_vec();
        for field in [0u16, 0, 1, 1] {
            end.extend(field.to_le_bytes());
        }
        let size = u32::try_from(crate::zip_directory::MAX_DIRECTORY_BYTES + 1).expect("budget fits a ZIP32 size");
        end.extend(size.to_le_bytes());
        end.extend(0u32.to_le_bytes());
        end.extend(0u16.to_le_bytes());
        end
    }

    #[test]
    fn a_large_ndjson_spool_is_classified_from_its_first_line() -> anyhow::Result<()> {
        // The size probe reads up to MAX_BYTES. A later resource is not the file header.
        let mut bytes = br#"{"resourceType":"Patient"}"#.to_vec();
        bytes.resize(crate::archive::MAX_BYTES - 1, b' ');
        bytes.extend_from_slice(b"\n{\"resourceType\":\"Basic\",\"schema\":\"ownhealth.clinical-archive/v1\"}\n");
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), bytes)?;
        check_upload_spool("records.ndjson", file.path(), true)?;
        Ok(())
    }

    #[test]
    fn upload_sniff_refuses_a_zip_directory_over_the_budget() {
        let zip = std::io::Cursor::new(end_record_over_the_directory_budget());
        assert_eq!(classify_zip(zip), "zip_directory_limit");
    }

    #[test]
    fn upload_sniff_keeps_the_blocking_task_error_typed() {
        let function = include_str!("documents.rs")
            .split_once("pub async fn classify_uploads(")
            .expect("the upload classification function exists")
            .1
            .split_once("kinds.push")
            .expect("the dispatch function queues the sniff result")
            .0;
        assert!(!function.contains("anyhow"), "{function}");
    }

    #[test]
    fn a_separator_inside_quotes_does_not_pick_the_delimiter() {
        let clarity = "Index,Timestamp (YYYY-MM-DDThh:mm:ss),Event Type,Glucose Value (mg/dL)";
        assert_eq!(csv_delimiter(&format!("{clarity},\"Notes;;;;;\"")), b',');
        assert_eq!(
            csv_delimiter("Index;Timestamp (YYYY-MM-DDThh:mm:ss);Event Type;\"a,b,c,d,e\""),
            b';'
        );
        assert_eq!(csv_delimiter("Index\tTimestamp\tEvent Type"), b'\t');
        assert_eq!(
            cgm_csv_kind(&format!("{clarity},\"Notes;;;;;\"")),
            Some("dexcom_clarity_csv")
        );
    }

    #[test]
    fn a_header_name_inside_a_quoted_cell_names_no_cgm_export() {
        // one quoted cell that holds a separator and a CGM header name is one cell, as the importer's
        // CSV reader reads it: the sniffer queues no CGM job the import would then refuse
        let clarity = "Index,Timestamp (YYYY-MM-DDThh:mm:ss),\"Notes,Event Type,Details\"";
        assert_eq!(cgm_csv_kind(clarity), None);
        let libre = "Device,Device Timestamp,\"Notes,Record Type\"";
        assert_eq!(cgm_csv_kind(libre), None);
        assert_eq!(
            sniff(
                "notes.csv",
                format!("{clarity}\n1,2026-11-14T20:00:17,x\n").as_bytes(),
                None
            ),
            "unknown"
        );
        // quoted header cells, a quoted cell with a separator and an escaped quote, still name the export
        assert_eq!(
            cgm_csv_kind("\"Index\",\"Timestamp (YYYY-MM-DDThh:mm:ss)\",\"Event Type\",\"a, \"\"b\"\"\""),
            Some("dexcom_clarity_csv")
        );
        assert_eq!(
            cgm_csv_kind("Gerät;Seriennummer;\"Gerätezeitstempel\";Aufzeichnungstyp;\"x;y\""),
            Some("libreview_csv")
        );
    }

    #[test]
    fn sniff_matches_python() {
        assert_eq!(sniff("a.pdf", b"%PDF-1.7", None), "pdf");
        assert_eq!(sniff("x", b"\x89PNG\r\n", None), "image");
        assert_eq!(sniff("x.HEIC", b"....", None), "image");
        assert_eq!(sniff("x.zip", b"PK\x03\x04", None), "unknown");
        assert_eq!(sniff("x.vcf.gz", b"\x1f\x8b", None), "vcf");
        assert_eq!(sniff("x.vcf.gz.tbi", b"\x1f\x8b", None), "tbi");
        assert_eq!(
            sniff("f.json", b"  {\"schema\": \"ownhealth.genome-facts/1\"}", None),
            "genome_facts"
        );
        assert_eq!(
            sniff("b.ndjson", b"{\"resourceType\":\"Observation\"}", None),
            "fhir_ndjson"
        );
        assert_eq!(sniff("b.json", b"\n{\"resourceType\":\"Bundle\"}", None), "fhir_json");
        assert_eq!(sniff("b.json", b"{\"a\":1}", None), "unknown");
        assert_eq!(sniff("b.txt", b"hello", None), "unknown");
    }

    #[test]
    fn raw_genome_data_is_named_and_refused_with_what_to_run() {
        // Made-up rows, from no person.
        let chip = b"# This data file generated by 23andMe at: Mon Jan 01 00:00:00 2024\nrs100000001\t1\t10001\tAA\n";
        assert_eq!(sniff("genome_x_v5_Full.txt", chip, None), "genome_chip");
        assert_eq!(sniff("reads_R1.fastq.gz", b"\x1f\x8b\x08", None), "genome_reads");
        assert_eq!(sniff("sample.bam", b"\x1f\x8b\x08", None), "genome_reads");
        assert_eq!(sniff("sample.cram", b"CRAM\x03\x01", None), "genome_reads");
        assert_eq!(sniff("sample.vcf", b"##fileformat=VCFv4.2\n", None), "genome_vcf_text");
        // a bgzipped VCF stays a VCF
        assert_eq!(sniff("sample.vcf.gz", b"\x1f\x8b\x08", None), "vcf");
        for (name, kind) in [
            ("genome.txt", "genome_chip"),
            ("s.bam", "genome_reads"),
            ("s.vcf", "genome_vcf_text"),
            ("s.vcf.gz", "vcf"),
        ] {
            let refused = refuse_uploads([name], &[kind])
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(
                refused.starts_with(&format!("{name}: ")) && refused.contains("OwnGenome"),
                "{refused}"
            );
        }
        // beside a facts file a VCF is attached, as before
        assert!(refuse_uploads(["f.json", "s.vcf.gz"], &["genome_facts", "vcf"]).is_ok());
    }

    fn one_member_zip(name: &str, body: &[u8]) -> zip::result::ZipResult<std::io::Cursor<Vec<u8>>> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(name, zip::write::SimpleFileOptions::default())?;
        std::io::Write::write_all(&mut zip, body)?;
        let mut out = zip.finish()?;
        out.set_position(0);
        Ok(out)
    }

    #[test]
    fn a_vendor_zip_of_a_chip_export_is_a_chip_file() -> zip::result::ZipResult<()> {
        let chip = b"#AncestryDNA raw data download\nrsid\tchromosome\tposition\tallele1\tallele2\nrs100000001\t1\t10001\tA\tA\n";
        assert_eq!(classify_zip(one_member_zip("AncestryDNA.txt", chip)?), "genome_chip");
        assert_eq!(classify_zip(one_member_zip("notes.txt", b"hello")?), "unknown");
        Ok(())
    }

    #[test]
    fn a_cgm_export_is_sniffed_by_its_header_row_in_each_language() {
        let libre = [
            "Glucose Data,Generated on,11-15-2026 09:00 AM UTC,Generated by,Lucía Rivera\r\nDevice,Serial Number,Device Timestamp,Record Type,Historic Glucose mg/dL\r\n",
            "Glukosewerte,Erstellt am,15-11-2026 09:00 UTC\nGerät,Seriennummer,Gerätezeitstempel,Aufzeichnungstyp,Glukosewert-Verlauf mmol/L\n",
            "Datos de glucosa,Generado el\nDispositivo,Número de serie,Sello de tiempo del dispositivo,Tipo de registro\n",
        ];
        for text in libre {
            assert_eq!(sniff("export.csv", text.as_bytes(), None), "libreview_csv", "{text}");
        }
        let clarity = [
            "Index,Timestamp (YYYY-MM-DDThh:mm:ss),Event Type,Event Subtype,Glucose Value (mg/dL)\n1,,FirstName\n",
            "\"Index\";\"Zeitstempel (JJJJ-MM-TTThh:mm:ss)\";\"Ereignisart\";\"Glukosewert (mmol/L)\"\n",
            "Índice,Marca de tiempo (AAAA-MM-DDThh:mm:ss),Tipo de evento,Valor de glucosa (mmol/L)\n",
        ];
        for text in clarity {
            assert_eq!(sniff("x.csv", text.as_bytes(), None), "dexcom_clarity_csv", "{text}");
        }
        // with a byte order mark, and saved again as Latin-1 by a spreadsheet
        let bom = [b"\xef\xbb\xbf".as_slice(), clarity[0].as_bytes()].concat();
        assert_eq!(sniff("x.csv", &bom, None), "dexcom_clarity_csv");
        let latin1: Vec<u8> = libre[1].chars().map(|c| c as u32 as u8).collect();
        assert!(std::str::from_utf8(&latin1).is_err());
        assert_eq!(sniff("x.csv", &latin1, None), "libreview_csv");
        // a CSV that only looks close: one of the two columns, or another table altogether
        for text in [
            "Device,Serial Number,Device Timestamp,Historic Glucose mg/dL\n",
            "Index,Event Type,Glucose Value (mg/dL)\n",
            "date,glucose\n2026-11-14,98\n",
            "\n\n\n\n\n\n\n\nDevice,Serial Number,Device Timestamp,Record Type\n",
        ] {
            assert_eq!(sniff("x.csv", text.as_bytes(), None), "unknown", "{text}");
        }
        assert_eq!(job_kind("libreview_csv"), Some("import.cgm_csv"));
        assert_eq!(job_kind("dexcom_clarity_csv"), Some("import.cgm_csv"));
        assert_eq!(mime("dexcom_clarity_csv"), Some("text/csv"));
    }

    #[test]
    fn a_clinical_document_root_is_sniffed_as_ccda() {
        let cases: [&[u8]; 5] = [
            b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ClinicalDocument xmlns=\"urn:hl7-org:v3\">",
            b"\xef\xbb\xbf<?xml version=\"1.0\"?><?xml-stylesheet type=\"text/xsl\" href=\"CDA.xsl\"?>\n<!-- a sample -->\n<ClinicalDocument>",
            b"  <cda:ClinicalDocument xmlns:cda=\"urn:hl7-org:v3\">",
            // a DOCTYPE goes to the importer, which refuses it with a reason
            b"<?xml version=\"1.0\"?><!DOCTYPE lolz [<!ENTITY lol \"lol\">]><ClinicalDocument>",
            b"<ClinicalDocument\n  xmlns=\"urn:hl7-org:v3\">",
        ];
        for head in cases {
            assert_eq!(
                sniff("record.xml", head, None),
                "ccda",
                "{}",
                String::from_utf8_lossy(head)
            );
        }
        for head in [
            b"<?xml version=\"1.0\"?><HealthData locale=\"en_US\">".as_slice(),
            b"<ClinicalDocumentX>",
            b"<!-- <ClinicalDocument> -->",
            b"<?xml version=\"1.0\"?><!-- never closed",
            b"ClinicalDocument",
        ] {
            assert_eq!(
                sniff("record.xml", head, None),
                "unknown",
                "{}",
                String::from_utf8_lossy(head)
            );
        }
        assert_eq!(job_kind("ccda"), Some("import.ccda"));
        assert_eq!(mime("ccda"), Some("application/hl7-cda+xml"));
    }

    /// Round 3 (CR3, CR4, CR5): a DOCTYPE whose internal subset quotes a `]`, a comment that holds a
    /// CGM header line, and a C-CDA document saved as UTF-16 (either byte order) all reach the C-CDA
    /// importer, which refuses the first and the last with their own reason.
    #[test]
    fn a_quoted_bracket_a_csv_comment_or_utf16_still_sniffs_as_ccda() {
        let quoted: &[u8] = b"<?xml version=\"1.0\"?><!DOCTYPE ClinicalDocument [<!ENTITY a \"]>\">]>\n<ClinicalDocument xmlns=\"urn:hl7-org:v3\">";
        let comment: &[u8] = b"<?xml version=\"1.0\"?>\n<!--\nDevice,Device Timestamp,Record Type\n-->\n<ClinicalDocument xmlns=\"urn:hl7-org:v3\">";
        // the comment's line alone is a LibreView header
        assert_eq!(
            sniff("x.csv", b"Device,Device Timestamp,Record Type\n", None),
            "libreview_csv"
        );
        let utf16 = |text: &str, le: bool| -> Vec<u8> {
            let bom: &[u8] = if le { b"\xff\xfe" } else { b"\xfe\xff" };
            let units = text
                .encode_utf16()
                .flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() });
            bom.iter().copied().chain(units).collect()
        };
        let cda = "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<ClinicalDocument xmlns=\"urn:hl7-org:v3\">";
        let (le, be) = (utf16(cda, true), utf16(cda, false));
        for head in [quoted, comment, le.as_slice(), be.as_slice()] {
            assert_eq!(
                sniff("record.xml", head, None),
                "ccda",
                "{}",
                String::from_utf8_lossy(head)
            );
        }
        // other UTF-16 text, and other XML with a DOCTYPE, stay unknown
        let health = utf16("<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<HealthData>", true);
        let doctype: &[u8] =
            b"<?xml version=\"1.0\"?><!DOCTYPE HealthData [<!ATTLIST HealthData a CDATA \"]\">]><HealthData>";
        for head in [health.as_slice(), doctype] {
            assert_eq!(
                sniff("record.xml", head, None),
                "unknown",
                "{}",
                String::from_utf8_lossy(head)
            );
        }
    }

    #[test]
    fn sniff_reads_the_zip_member_list() -> anyhow::Result<()> {
        use std::io::Write;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("export.zip");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&path)?);
        z.start_file(
            "apple_health_export/export.xml",
            zip::write::SimpleFileOptions::default(),
        )?;
        z.write_all(b"<HealthData/>")?;
        z.finish()?;
        assert_eq!(sniff("export.zip", b"PK\x03\x04", Some(&path)), "apple_health_zip");
        let bad = dir.path().join("bad.zip");
        std::fs::write(&bad, b"PK\x03\x04truncated")?;
        assert_eq!(sniff("bad.zip", b"PK\x03\x04", Some(&bad)), "broken_zip");
        Ok(())
    }

    /// The start of a main export as iOS writes it: the DTD names the root.
    const HEALTH_DATA: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE HealthData [\n\
        <!-- HealthKit Export Version: 14 -->\n<!ELEMENT HealthData (ExportDate,Me,(Record)*)>\n]>\n\
        <HealthData locale=\"es_ES\">\n <ExportDate value=\"2026-11-07 08:00:00 +0100\"/>\n\
        <Me HKCharacteristicTypeIdentifierDateOfBirth=\"1979-05-14\"/>\n</HealthData>\n";
    /// The clinical-document twin iOS writes beside it.
    const CDA: &str = "<?xml version=\"1.0\"?>\n<?xml-stylesheet type=\"text/xsl\" href=\"CDA.xsl\"?>\n\
        <ClinicalDocument xmlns=\"urn:hl7-org:v3\"/>\n";

    /// A stored zip of `(name, body)` members. Without `utf8_flag` the UTF-8 name flag (bit 11 of
    /// the general purpose flags) the writer sets for a non-ASCII name is cleared again, in the local
    /// and the central headers, as an iPhone leaves it.
    fn zip_of(members: &[(&str, &str)], utf8_flag: bool) -> anyhow::Result<Vec<u8>> {
        use std::io::Write;
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, body) in members {
            z.start_file(*name, opts)?;
            z.write_all(body.as_bytes())?;
        }
        let mut bytes = z.finish()?.into_inner();
        if !utf8_flag {
            for (signature, flags) in [(b"PK\x03\x04", 6), (b"PK\x01\x02", 8)] {
                let starts: Vec<usize> = bytes
                    .windows(4)
                    .enumerate()
                    .filter_map(|(i, w)| (w == signature).then_some(i))
                    .collect();
                assert_eq!(starts.len(), members.len(), "one header of each kind per member");
                for start in starts {
                    bytes[start + flags + 1] &= !0x08;
                }
            }
        }
        Ok(bytes)
    }

    /// The main export's name, as the sniffer and the importer find it.
    fn exports_in(bytes: &[u8]) -> anyhow::Result<Vec<String>> {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
        let found = apple_health_exports(&mut archive, ExportScan::Upload);
        found
            .into_iter()
            .map(|i| {
                Ok(archive
                    .name_for_index(i)
                    .ok_or_else(|| anyhow::anyhow!("no member {i}"))??
                    .into_owned())
            })
            .collect()
    }

    #[test]
    fn an_apple_health_export_is_found_whatever_the_phone_language_named_it() -> anyhow::Result<()> {
        let nfd = "apple_health_export/exportacio\u{301}n.xml";
        let nfc = "apple_health_export/exportaci\u{f3}n.xml";
        let cases: [(&str, &str, bool); 6] = [
            (
                "apple_health_export/export.xml",
                "apple_health_export/export_cda.xml",
                true,
            ),
            // some iOS versions capitalise it; Portuguese translates it and keeps the CDA name
            (
                "apple_health_export/Export.xml",
                "apple_health_export/Export_cda.xml",
                true,
            ),
            (
                "apple_health_export/exportar.xml",
                "apple_health_export/export_cda.xml",
                true,
            ),
            // Spanish: decomposed and without the UTF-8 flag, as an iPhone writes it
            (nfd, "apple_health_export/exportacio\u{301}n_cda.xml", false),
            (nfd, "apple_health_export/exportacion_cda.xml", false),
            // the same name composed and flagged, as a zip made again on a computer can hold it
            (nfc, "apple_health_export/exportaci\u{f3}n_cda.xml", true),
        ];
        let dir = tempfile::tempdir()?;
        for (main, cda, flag) in cases {
            let bytes = zip_of(&[(cda, CDA), (main, HEALTH_DATA)], flag)?;
            // the member is read back under its UTF-8 name, the flag or not
            assert_eq!(exports_in(&bytes)?, [main], "{main}");
            let path = dir.path().join("exportación.zip");
            std::fs::write(&path, &bytes)?;
            // an upload and an arrival in a watched folder take the same rule
            assert_eq!(
                sniff("exportación.zip", &bytes, Some(&path)),
                "apple_health_zip",
                "{main}"
            );
            assert_eq!(
                sniff_reader("exportación.zip", std::io::Cursor::new(&bytes))?,
                "apple_health_zip",
                "{main}"
            );
        }
        Ok(())
    }

    #[test]
    fn other_xml_in_a_zip_is_no_apple_health_export() -> anyhow::Result<()> {
        // the clinical-document twin alone, an unrelated XML file, and an XML that only mentions HealthData
        let bytes = zip_of(
            &[
                ("apple_health_export/exportacio\u{301}n_cda.xml", CDA),
                ("notes.xml", "<notes>HealthData</notes>"),
                ("health.xml", "<!-- <HealthData> --><Other/>"),
            ],
            false,
        )?;
        assert!(exports_in(&bytes)?.is_empty());
        assert_eq!(sniff_reader("other.zip", std::io::Cursor::new(&bytes))?, "unknown");
        Ok(())
    }

    #[test]
    fn only_the_first_xml_members_are_opened_and_the_clinical_twin_takes_no_place() -> anyhow::Result<()> {
        let names: Vec<String> = (0..APPLE_HEALTH_SNIFF_MEMBERS)
            .map(|i| format!("notes/{i}.xml"))
            .collect();
        let others: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "<notes/>")).collect();
        let main = ("apple_health_export/exportar.xml", HEALTH_DATA);
        let cda = ("apple_health_export/export_cda.xml", CDA);
        // as many other XML members as the bound: the export after them is not opened
        let bytes = zip_of(&[others.as_slice(), &[main]].concat(), true)?;
        assert!(exports_in(&bytes)?.is_empty());
        assert_eq!(sniff_reader("many.zip", std::io::Cursor::new(&bytes))?, "unknown");
        // the importer opens them all
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes))?;
        assert_eq!(
            apple_health_exports(&mut archive, ExportScan::Import),
            [APPLE_HEALTH_SNIFF_MEMBERS]
        );
        // one fewer and it is, also with the clinical twin before it
        let fewer = [&others[1..], &[cda, main]].concat();
        assert_eq!(exports_in(&zip_of(&fewer, true)?)?, [main.0]);
        Ok(())
    }

    #[test]
    fn a_member_whose_root_the_head_does_not_reach_counts_only_for_the_importer() -> anyhow::Result<()> {
        // no DOCTYPE, whose name would decide the root before the comment
        let late = format!(
            "<?xml version=\"1.0\"?>\n<!-- {} -->\n<HealthData/>\n",
            "x".repeat(5000)
        );
        let unclosed = format!("<!-- {}", "x".repeat(5000));
        let bytes = zip_of(
            &[
                ("apple_health_export/export.xml", HEALTH_DATA),
                ("apple_health_export/exportar.xml", &late),
                ("notes/unclosed.xml", &unclosed),
                // a whole file that never reaches a root element has none
                ("notes/short.xml", "<!-- never closed"),
                ("notes/blank.xml", "  \n"),
            ],
            true,
        )?;
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes))?;
        assert_eq!(apple_health_exports(&mut archive, ExportScan::Upload), [0]);
        assert_eq!(apple_health_exports(&mut archive, ExportScan::Import), [0, 1, 2]);
        Ok(())
    }

    #[test]
    fn only_the_upload_sniffer_skips_a_clinical_twin_by_its_name() -> anyhow::Result<()> {
        let bytes = zip_of(
            &[
                ("apple_health_export/export.xml", HEALTH_DATA),
                ("apple_health_export/export_cda.xml", CDA),
                ("b/backup_cda.xml", HEALTH_DATA),
            ],
            true,
        )?;
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes))?;
        assert_eq!(apple_health_exports(&mut archive, ExportScan::Upload), [0]);
        // the real twin is read and is no export; the HealthData file under a twin's name is one
        assert_eq!(apple_health_exports(&mut archive, ExportScan::Import), [0, 2]);
        Ok(())
    }

    #[test]
    fn a_zip_with_two_exports_names_both() -> anyhow::Result<()> {
        let bytes = zip_of(
            &[
                ("a/apple_health_export/export.xml", HEALTH_DATA),
                ("b/apple_health_export/exportar.xml", HEALTH_DATA),
            ],
            true,
        )?;
        assert_eq!(
            exports_in(&bytes)?,
            ["a/apple_health_export/export.xml", "b/apple_health_export/exportar.xml"]
        );
        // still an Apple Health upload: the import refuses it and names both
        assert_eq!(
            sniff_reader("two.zip", std::io::Cursor::new(&bytes))?,
            "apple_health_zip"
        );
        Ok(())
    }

    #[test]
    fn filenames_are_cut_at_255_characters() {
        assert_eq!(short_filename(Some("")), None);
        assert_eq!(short_filename(None), None);
        assert_eq!(
            short_filename(Some(&"é".repeat(300))).map(|s| s.chars().count()),
            Some(255)
        );
    }

    /// A database runs every migration it lacks, so one with a lower number can come last and replace the whole rule.
    /// Whichever comes last, nothing may get lost: the highest number has every table, function and key of the others,
    /// and each one from 1911 on repeats the setting of the function, because replacing a function drops it.
    #[test]
    fn the_highest_sql_rule_reads_all_that_the_others_read() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../migrations");
        let word = regex::Regex::new(r"'[^']+'|\boh_\w+|\b(?:from|join)\s+[a-z_]+").expect("a pattern");
        let mut rules: Vec<(String, BTreeSet<String>, bool)> = std::fs::read_dir(&dir)
            .expect("migrations")
            .flatten()
            .filter_map(|file| {
                let sql = std::fs::read_to_string(file.path()).ok()?;
                let def = &sql[sql.find("function oh_document_is_sensitive(")?..];
                let (head, body) = def.split_once("$$")?;
                let words = word.find_iter(body.split("$$").next()?).map(|found| {
                    let found = found.as_str();
                    found.rsplit_once(' ').map_or(found, |(_, table)| table).to_string()
                });
                let name = file.file_name().to_string_lossy().into_owned();
                Some((name, words.collect(), head.contains(" set jit = off ")))
            })
            .collect();
        rules.sort();
        let slow: Vec<_> = rules
            .iter()
            .filter(|(file, _, set)| file.as_str() >= "1911" && !set)
            .map(|(file, ..)| file)
            .collect();
        assert!(slow.is_empty(), "add `set jit = off` to the function in {slow:?}");
        let (highest, read, _) = rules.pop().expect("the rule");
        assert!(rules.len() >= 5, "{rules:?}");
        for (file, words, _) in rules {
            let lost: Vec<_> = words.difference(&read).collect();
            assert!(lost.is_empty(), "{highest} does not read what {file} reads: {lost:?}");
        }
    }
}
