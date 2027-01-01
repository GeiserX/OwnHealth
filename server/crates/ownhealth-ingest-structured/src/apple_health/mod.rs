//! Apple Health export.zip import (`ingest/apple_health/__init__.py`; connectors.md 2.2 and 4). Job
//! kind `import.apple_health`.
//!
//! - `export.xml` (named in the phone's language, `exportación.xml` in Spanish: exactly one member
//!   that `documents::apple_health_exports` finds) is streamed (`parse::ExportReader`, constant
//!   memory) straight from the zip on a blocking thread. Samples stage on disk before the profile
//!   lock, then go to `wearable_sample` through COPY. The touched hour and day rollups are rebuilt. Every raw sample
//!   is kept: the Watch and the iPhone both stay, and `wearables::series` picks one per day by
//!   source priority.
//! - `clinical-records/*.json` are FHIR R4 resources and go through `fhir::import_resources`.
//! - `electrocardiograms/*.csv` are stored as documents of type `ecg`.
//! - The birth date in `<Me>` must match the profile: a different one stops the import (wrong profile).
//!   One day off (a time-zone shift on the phone) holds the export as a `document_identity` item
//!   until the owner confirms it is theirs ([`confirm_birth_date`]) or discards it.
//! - Members read whole (clinical JSON, ECG CSV) are capped in size, each and per group in total, and
//!   the zip in member count, so a small zip that inflates to gigabytes stops the job instead of the
//!   process.
//! - The space the import needs is estimated and checked before the first write, and again with every
//!   batch it spools. An import with too little of it waits, leaves nothing behind and runs again
//!   (`ownhealth_core::storage`).
//!
//! Errors: `Error::Upload` is Python's `PermanentJobError` raised by the importer itself (the job
//! fails for good with that message); `Error::Invalid` is a file that does not read (bad zip, XML or
//! JSON), which the job also fails for good, as "not a readable Apple Health export".

pub mod parse;
pub mod synthetic;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::access::get_profile;
use ownhealth_core::blobs::{BlobOwner, BlobStore, Hold, ImportHold};
use ownhealth_core::documents::{DigestKey, LEFT_WITH_EXPORT, NewDocument, create_document};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::lock_set::{RowMode, lock_document};
use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};
use ownhealth_core::review_locks;
use ownhealth_core::storage::{Full, HEADROOM, Room, Volume};
use ownhealth_core::{Error, Result};
use serde_json::{Map, Value, json};
use sqlx::{Connection as _, PgConnection};
use tokio::io::AsyncBufReadExt as _;
use uuid::Uuid;
use zip::result::ZipError;

use crate::fhir::{self, Entry};
use crate::wearables;
use parse::ExportReader;

pub const BATCH: usize = 10_000;
pub const PROVIDER: &str = "apple_health";
pub const MAX_MEMBERS: usize = 50_000;
const MAX_SAMPLE_SPOOL_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// How many bytes of export.xml count as one byte of the sample spool in the check before the work
/// starts. A record of the synthetic export takes 4.8, and a real export also holds records that are not
/// imported. The number is higher on purpose: an estimate that is too low is caught by the check of each
/// batch, and one that is too high would hold back an import that fits.
const XML_PER_SPOOLED_BYTE: u64 = 8;
/// One FHIR resource.
pub const MAX_CLINICAL_BYTES: u64 = 20 * 1024 * 1024;
/// One 30 s recording is a few hundred KB.
pub const MAX_ECG_BYTES: u64 = 5 * 1024 * 1024;
/// All clinical records together: they are held in memory at once.
pub const MAX_CLINICAL_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
/// All ECG recordings together.
pub const MAX_ECG_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

fn unreadable(e: impl std::fmt::Display) -> Error {
    Error::Invalid(e.to_string())
}

/// A zip that does not read. A full disk stays one.
fn bad_zip(error: ZipError) -> Error {
    let invalid = unreadable(&error);
    match error {
        ZipError::Io(e) => Some(Error::Io(e)).filter(|e| Full::of(e).is_some()).unwrap_or(invalid),
        _ => invalid,
    }
}

struct Members {
    /// The index of the main export member.
    export: usize,
    clinical: Vec<String>,
    ecg: Vec<String>,
    /// An estimate of the sample spool, from the size the zip declares for the export: never a limit.
    samples_bytes: u64,
    /// The declared size of all ECG recordings.
    ecg_bytes: u64,
}

fn open_zip(path: &Path) -> Result<zip::ZipArchive<std::fs::File>> {
    zip::ZipArchive::new(std::fs::File::open(path)?).map_err(bad_zip)
}

/// The members, checked before anything is read or written: the member count, and the declared size
/// of every member read whole (reads are cut at that size too).
fn members<R: Read + Seek>(z: &mut zip::ZipArchive<R>) -> Result<Members> {
    if z.len() > MAX_MEMBERS {
        return Err(Error::Upload(format!(
            "the zip holds more than {MAX_MEMBERS} files: not an Apple Health export"
        )));
    }
    // every XML member, so a second export is never skipped (the member count was checked above)
    let exports = ownhealth_core::documents::apple_health_exports(z, ownhealth_core::documents::ExportScan::Import);
    let export = match exports.as_slice() {
        [export] => *export,
        [] => return Err(Error::Upload("no export.xml in the zip".into())),
        several => {
            let names: Vec<String> = several
                .iter()
                .filter_map(|i| z.name_for_index(*i)?.ok().map(|name| name.into_owned()))
                .collect();
            return Err(Error::Upload(format!(
                "the zip holds {} Apple Health exports ({}): import each export on its own",
                several.len(),
                names.join(", ")
            )));
        }
    };
    let mut m = Members {
        export,
        clinical: Vec::new(),
        ecg: Vec::new(),
        samples_bytes: 0,
        ecg_bytes: 0,
    };
    let mut sizes: BTreeMap<String, u64> = BTreeMap::new();
    for i in 0..z.len() {
        let f = z.by_index_raw(i).map_err(bad_zip)?;
        let name = f.name().map_err(unreadable)?.to_string();
        let low = name.to_lowercase();
        let rooted = format!("/{low}");
        if rooted.contains("/clinical-records/") && low.ends_with(".json") {
            m.clinical.push(name.clone());
        } else if rooted.contains("/electrocardiograms/") && low.ends_with(".csv") {
            m.ecg.push(name.clone());
        }
        if i == export {
            m.samples_bytes = (f.size() / XML_PER_SPOOLED_BYTE).min(MAX_SAMPLE_SPOOL_BYTES);
        }
        sizes.insert(name, f.size());
    }
    m.clinical.sort();
    m.ecg.sort();
    check_sizes(&m.clinical, &sizes, MAX_CLINICAL_BYTES, MAX_CLINICAL_TOTAL_BYTES)?;
    check_sizes(&m.ecg, &sizes, MAX_ECG_BYTES, MAX_ECG_TOTAL_BYTES)?;
    m.ecg_bytes = m.ecg.iter().filter_map(|name| sizes.get(name)).sum();
    Ok(m)
}

fn too_big(name: &str, cap: u64) -> Error {
    Error::Upload(format!(
        "{name}: over {} MB, not an Apple Health export file",
        cap / (1024 * 1024)
    ))
}

fn too_big_total(total: u64) -> Error {
    Error::Upload(format!(
        "these files are over {} MB together: not an Apple Health export",
        total / (1024 * 1024)
    ))
}

/// The declared size of each member against `cap`, and of all of them against `total`.
fn check_sizes(names: &[String], sizes: &BTreeMap<String, u64>, cap: u64, total: u64) -> Result<()> {
    let mut sum = 0u64;
    for name in names {
        let size = sizes.get(name).copied().unwrap_or(0);
        if size > cap {
            return Err(too_big(name, cap));
        }
        sum = sum.saturating_add(size);
        if sum > total {
            return Err(too_big_total(total));
        }
    }
    Ok(())
}

/// Read whole members, never more than `cap` bytes each nor `total` bytes together: the bytes
/// actually inflated count, since the declared sizes can lie.
fn read_members(path: &Path, names: &[String], cap: u64, total: u64) -> Result<Vec<(String, Vec<u8>)>> {
    let mut z = open_zip(path)?;
    let mut out = Vec::with_capacity(names.len());
    let mut left = total;
    for name in names {
        let f = z.by_name(name).map_err(bad_zip)?;
        let limit = cap.min(left);
        let mut data = Vec::new();
        f.take(limit + 1).read_to_end(&mut data).map_err(unreadable)?;
        let n = data.len() as u64;
        if n > limit {
            return Err(if n > cap {
                too_big(name, cap)
            } else {
                too_big_total(total)
            });
        }
        left -= n;
        out.push((name.clone(), data));
    }
    Ok(out)
}

/// What the reader learnt besides the samples.
struct ReadInfo {
    birth_date: Option<NaiveDate>,
    export_date: Option<String>,
    not_imported: Vec<(String, i64)>,
}

struct TempFile {
    path: PathBuf,
    _held: Option<std::fs::File>,
}

impl TempFile {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// An Apple Health export ZIP parsed off-lock so the profile lock covers only database writes.
pub(crate) struct ParsedExport {
    samples_file: TempFile,
    staged: i64,
    devices: Vec<String>,
    metrics: BTreeSet<String>,
    info: ReadInfo,
    entries: Vec<Entry>,
    /// ECG members spooled to `ecg_file` as (name, offset, length, SHA-256 hex taken while staging, as
    /// the blob store names the file), read back one at a time after the clinical entries are dropped,
    /// so both never sit in memory together.
    ecgs: Vec<SpooledEcg>,
    ecg_file: TempFile,
    clinical_count: usize,
    ecg_count: usize,
}

impl ParsedExport {
    /// Whether the export's clinical records hold a relative ([`fhir::carries_relatives`]).
    pub(crate) fn carries_relatives(&self) -> bool {
        fhir::carries_relatives(&self.entries)
    }

    /// The files its import stores beside the upload: the recordings.
    pub(crate) fn recordings(&self) -> Vec<&str> {
        self.ecgs.iter().map(|(_, _, _, sha)| sha.as_str()).collect()
    }
}

/// `error` of a write to the store's tmp folder, naming the volume when it is full.
fn temporary_io(blobs: &BlobStore, error: std::io::Error) -> Error {
    blobs.name_full(Volume::Temporary, error).into()
}

/// The free space of the two spools of one export.
struct SpoolSpace<'a> {
    blobs: &'a BlobStore,
    /// What this import holds in the tmp folder: its decrypted copy, then the spools. All of it goes
    /// when the import stops, so the next run finds it free.
    held: u64,
    /// The estimate of all the import needs there.
    expected: u64,
}

impl<'a> SpoolSpace<'a> {
    /// Check that the import `m` describes fits. `copy` is the size of the decrypted copy of the zip,
    /// and `held` how much of it is on disk already.
    fn check(blobs: &'a BlobStore, m: &Members, copy: u64, held: u64) -> Result<SpoolSpace<'a>> {
        let mut spaces = blobs.spaces()?;
        spaces.temporary.free = spaces.temporary.free.saturating_add(held);
        if spaces.temporary.volume == spaces.documents.volume {
            spaces.documents.free = spaces.temporary.free;
        }
        let temporary = copy.saturating_add(m.samples_bytes).saturating_add(m.ecg_bytes);
        // the recordings are stored as documents while their spool still exists
        spaces.check(temporary, m.ecg_bytes)?;
        Ok(SpoolSpace {
            blobs,
            held,
            expected: temporary.saturating_add(HEADROOM),
        })
    }

    /// Recheck free space and write under the same lock for every spool on this store.
    fn write(&mut self, out: &mut impl Write, dir: &File, batch: &[u8]) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let bytes = batch.len() as u64;
        dir.lock()?;
        let written = (|| {
            let spaces = self.blobs.spaces()?;
            let free = spaces.temporary.free;
            if free.saturating_sub(HEADROOM) < bytes {
                return Err(Full {
                    volume: spaces.role(Volume::Temporary),
                    room: Some(Room {
                        needed: self.expected.max(self.held + bytes + HEADROOM),
                        free: free.saturating_add(self.held),
                    }),
                }
                .into());
            }
            out.write_all(batch).map_err(|e| temporary_io(self.blobs, e))
        })();
        let unlocked = dir.unlock();
        written?;
        unlocked?;
        self.held += bytes;
        Ok(())
    }
}

fn spool_full() -> Error {
    Error::Upload("Apple Health sample spool exceeds the configured staging disk budget".into())
}

/// An ECG member's name, offset and length in the spool, and its SHA-256 hex.
type SpooledEcg = (String, u64, usize, String);

/// Copy the ECG members into a locked private spool, one member in memory at a time, under the same
/// size caps as [`read_members`].
fn spool_ecgs(
    path: &Path,
    names: &[String],
    spool: &TempFile,
    space: &mut SpoolSpace<'_>,
) -> Result<(Vec<SpooledEcg>, File)> {
    use sha2::Digest as _;
    let mut out =
        ownhealth_core::blobs::create_locked_private(spool.path()).map_err(|e| temporary_io(space.blobs, e))?;
    let dir = File::open(
        spool
            .path()
            .parent()
            .ok_or_else(|| unreadable("missing staging directory"))?,
    )?;
    let mut z = open_zip(path)?;
    let mut spooled = Vec::with_capacity(names.len());
    let (mut offset, mut left) = (0u64, MAX_ECG_TOTAL_BYTES);
    for name in names {
        let f = z.by_name(name).map_err(bad_zip)?;
        let limit = MAX_ECG_BYTES.min(left);
        let mut data = Vec::new();
        f.take(limit + 1).read_to_end(&mut data).map_err(unreadable)?;
        let n = data.len() as u64;
        if n > limit {
            return Err(if n > MAX_ECG_BYTES {
                too_big(name, MAX_ECG_BYTES)
            } else {
                too_big_total(MAX_ECG_TOTAL_BYTES)
            });
        }
        left -= n;
        space.write(&mut out, &dir, &data)?;
        spooled.push((
            name.clone(),
            offset,
            data.len(),
            hex::encode(sha2::Sha256::digest(&data)),
        ));
        offset += n;
    }
    Ok((spooled, out))
}

/// `copied` is the size of the zip at `path` when it is a decrypted copy, which takes space, and 0 when it
/// is a link to the stored file.
fn parse_export_sync(
    blobs: &BlobStore,
    path: &Path,
    copied: u64,
    temp_path: PathBuf,
    ecg_path: PathBuf,
    max_bytes: u64,
) -> Result<ParsedExport> {
    let m = members(&mut open_zip(path)?)?;
    let mut space = SpoolSpace::check(blobs, &m, copied, copied)?;
    let mut samples_file = TempFile {
        path: temp_path,
        _held: None,
    };
    let mut devices: Vec<String> = Vec::new();
    let mut device_indices: BTreeMap<String, usize> = BTreeMap::new();
    let mut metrics: BTreeSet<String> = BTreeSet::new();
    let mut staged = 0i64;
    let info = {
        let mut z = open_zip(path)?;
        let f = z.by_index(m.export).map_err(bad_zip)?;
        let mut reader = ExportReader::new(BufReader::with_capacity(64 * 1024, f));
        // Create under an unswept name, acquire the exclusive lock, and rename into place so
        // BlobStore::sweep_tmp can never observe or unlink an unlocked live temp file.
        let mut out =
            ownhealth_core::blobs::create_locked_private(samples_file.path()).map_err(|e| temporary_io(blobs, e))?;
        let dir = File::open(
            samples_file
                .path()
                .parent()
                .ok_or_else(|| unreadable("missing staging directory"))?,
        )?;
        let mut batch = String::new();
        let mut budget_remaining = max_bytes;
        while let Some(s) = reader.next_sample().map_err(unreadable)? {
            let dev_idx = match device_indices.get(&s.device) {
                Some(&idx) => idx,
                None => {
                    let idx = devices.len();
                    devices.push(s.device.clone());
                    device_indices.insert(s.device, idx);
                    idx
                }
            };
            metrics.insert(s.metric.to_string());
            let t_end = s.t_end.as_ref().map_or_else(|| "\\N".to_string(), copy_ts);
            let start = batch.len();
            writeln!(
                batch,
                "{}\t{}\t{t_end}\t{}\t{}\t{dev_idx}",
                s.metric,
                copy_ts(&s.t),
                copy_real(s.v),
                s.tz_offset_min
            )
            .expect("writing to a string");
            let bytes = (batch.len() - start) as u64;
            budget_remaining = budget_remaining.checked_sub(bytes).ok_or_else(spool_full)?;
            staged += 1;
            if staged % BATCH as i64 == 0 {
                space.write(&mut out, &dir, batch.as_bytes())?;
                batch.clear();
            }
        }
        space.write(&mut out, &dir, batch.as_bytes())?;
        samples_file._held = Some(out);
        ReadInfo {
            birth_date: reader.birth_date(),
            export_date: reader.export_date.clone(),
            not_imported: reader.most_common(30),
        }
    };
    let clinical = read_members(path, &m.clinical, MAX_CLINICAL_BYTES, MAX_CLINICAL_TOTAL_BYTES)?;
    let mut entries = Vec::with_capacity(clinical.len());
    for (name, data) in clinical {
        let resource: Value = serde_json::from_slice(&data).map_err(unreadable)?;
        entries.push(Entry {
            pointer: name,
            resource,
            full_url: None,
        });
    }
    let mut ecg_file = TempFile {
        path: ecg_path,
        _held: None,
    };
    let (ecgs, held) = spool_ecgs(path, &m.ecg, &ecg_file, &mut space)?;
    ecg_file._held = Some(held);
    Ok(ParsedExport {
        samples_file,
        staged,
        devices,
        metrics,
        info,
        entries,
        ecgs,
        ecg_file,
        clinical_count: m.clinical.len(),
        ecg_count: m.ecg.len(),
    })
}

pub(crate) async fn parse_export(blobs: &BlobStore, owner: BlobOwner, sha: &str) -> Result<ParsedExport> {
    // A sealed export is decrypted into a copy: look into it and check the space before that copy is
    // made. A plain one is only linked, and checked through the link.
    let copied = if blobs.is_sealed(owner, sha)? {
        let (store, sha) = (blobs.clone(), sha.to_string());
        tokio::task::spawn_blocking(move || -> Result<u64> {
            let size = store.size(owner, &sha)?;
            let mut z = zip::ZipArchive::new(store.open_seek(owner, &sha)?).map_err(bad_zip)?;
            SpoolSpace::check(&store, &members(&mut z)?, size, 0)?;
            Ok(size)
        })
        .await
        .map_err(unreadable)??
    } else {
        0
    };
    let copy = blobs.with_local_copy(owner, sha)?;
    let temp_path = blobs.staging_path(&format!("copy-ah-{}.tsv", Uuid::new_v4()))?;
    let ecg_path = blobs.staging_path(&format!("copy-ah-ecg-{}.csv", Uuid::new_v4()))?;
    let store = blobs.clone();
    tokio::task::spawn_blocking(move || {
        parse_export_sync(&store, copy.path(), copied, temp_path, ecg_path, MAX_SAMPLE_SPOOL_BYTES)
    })
    .await
    .map_err(unreadable)?
}

/// The reason code of a `document_identity` item filed for an export whose birth date is one day
/// off the profile's.
pub const BIRTH_DATE_REASON: &str = "birth_date_one_day";
/// The reason that replaces [`BIRTH_DATE_REASON`] on a held export once the profile's birth date has
/// moved two or more days from the export's: no confirmation can succeed, so the owner can only
/// discard the export (see [`refresh_birth_date_hold`]).
pub const BIRTH_DATE_FAR_REASON: &str = "birth_date_mismatch";
/// The document flag a confirmation sets: `{"export": date, "profile": date}`.
const BIRTH_DATE_FLAG: &str = "birth_date_confirmed";
/// The refusal of a confirmation made against a profile birth date that changed while the item was
/// open (see [`confirm_birth_date`] and [`refresh_birth_date_hold`]).
pub const BIRTH_DATE_CHANGED: &str =
    "the profile's birth date changed while this export waited for review: check the dates shown now and confirm again";

/// How the birth date in `<Me>` compares with the profile's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BirthDateCheck {
    Matched,
    /// The export or the profile has no birth date: nothing to compare.
    Missing,
    /// One day apart: a time-zone shift on the phone, or a slip when it was typed. The owner decides.
    OneDayOff {
        export: NaiveDate,
        profile: NaiveDate,
    },
    /// Further apart: another person's export.
    Mismatch,
}

pub fn check_birth_date(export: Option<NaiveDate>, profile: Option<NaiveDate>) -> BirthDateCheck {
    match (export, profile) {
        (Some(e), Some(p)) if e == p => BirthDateCheck::Matched,
        (Some(e), Some(p)) if (e - p).num_days().abs() == 1 => BirthDateCheck::OneDayOff { export: e, profile: p },
        (Some(_), Some(_)) => BirthDateCheck::Mismatch,
        _ => BirthDateCheck::Missing,
    }
}

/// Whether the owner confirmed this very pair of dates. A later change of the profile's birth date
/// asks again.
fn birth_date_confirmed(flags: &Value, export: NaiveDate, profile: NaiveDate) -> bool {
    let Some(c) = flags.get(BIRTH_DATE_FLAG) else {
        return false;
    };
    c["export"].as_str() == Some(&export.to_string()) && c["profile"].as_str() == Some(&profile.to_string())
}

/// Hold the export for its owner: one open `document_identity` item that names both dates. The
/// document stays on its profile with nothing imported until the owner confirms it or discards it.
async fn hold_for_birth_date(
    conn: &mut PgConnection,
    household_id: Uuid,
    profile_id: Uuid,
    document_id: Uuid,
    export: NaiveDate,
    profile: NaiveDate,
) -> Result<()> {
    let open: Option<Uuid> = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'document_identity' \
         and status = 'open' and reasons && array[$2, $3]",
    )
    .bind(document_id)
    .bind(BIRTH_DATE_REASON)
    .bind(BIRTH_DATE_FAR_REASON)
    .fetch_optional(&mut *conn)
    .await?;
    if open.is_some() {
        return Ok(());
    }
    ownhealth_core::review::create_item(
        conn,
        &ownhealth_core::review::ReviewItemIn {
            kind: "document_identity".into(),
            household_id: Some(household_id),
            profile_id: Some(profile_id),
            payload: json!({
                "document_id": document_id.to_string(),
                "uploaded_to": profile_id.to_string(),
                "suggested_profile_id": profile_id.to_string(),
                "export_birth_date": export.to_string(),
                "profile_birth_date": profile.to_string(),
            }),
            reasons: vec![BIRTH_DATE_REASON.into()],
            document_id: Some(document_id),
            ref_table: Some("profile".into()),
            ref_id: Some(profile_id),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

/// Whether `item` holds an export for its birth date (see [`check_birth_date`]).
pub fn holds_birth_date(item: &ownhealth_core::review::ReviewItem) -> bool {
    item.kind == "document_identity"
        && item
            .reasons
            .iter()
            .any(|r| r == BIRTH_DATE_REASON || r == BIRTH_DATE_FAR_REASON)
}

/// The two birth dates a held export names: the export's (`<Me>`) and the profile's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BirthDates {
    pub export: NaiveDate,
    pub profile: NaiveDate,
}

impl BirthDates {
    /// The pair the reviewer saw, from an accept's `edits.birth_dates`
    /// (`{"export": "YYYY-MM-DD", "profile": "YYYY-MM-DD"}`). A confirmation without it is refused:
    /// it would act on whatever the item names by the time it lands, not on what was shown.
    pub fn seen(edits: Option<&Value>) -> Result<Self> {
        let pair = edits.and_then(|e| e.get("birth_dates"));
        let date = |key: &str| {
            pair.and_then(|p| p.get(key))
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<NaiveDate>().ok())
        };
        match (date("export"), date("profile")) {
            (Some(export), Some(profile)) => Ok(Self { export, profile }),
            _ => Err(Error::Invalid(
                "edits.birth_dates must name the two birth dates shown: {\"export\": \"YYYY-MM-DD\", \"profile\": \"YYYY-MM-DD\"}"
                    .into(),
            )),
        }
    }
}

/// What a confirmation did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Confirmation {
    /// The pair stored on the document, which is always the pair the reviewer saw. `None` when the
    /// profile meanwhile carries the export's date or none: nothing was left to confirm.
    pub recorded: Option<BirthDates>,
    /// The import queued again for the stored export.
    pub job: Option<i64>,
}

/// The owner says the held export is theirs, having seen the dates `seen`. Records `seen` on the
/// document, and only `seen`, then runs the same import again from the stored file. The profile's
/// birth date does not change.
///
/// What the item's payload says does not matter here: a review page may show an older copy of it. The
/// export's date is fixed by the file, and the profile's is read under the caller's lock on the profile
/// row (the review accept locks the item's profile before the document), so it cannot change before
/// the commit. When the profile now carries `seen.profile`, `seen` is recorded. When it carries the
/// export's date, or none, nothing is left to confirm: nothing is recorded and the import runs. Any
/// other date means the reviewer answered about dates that no longer hold: it writes nothing and fails
/// with [`BIRTH_DATE_CHANGED`].
pub async fn confirm_birth_date(
    conn: &mut PgConnection,
    item: &ownhealth_core::review::ReviewItem,
    user_id: Uuid,
    seen: BirthDates,
) -> Result<Confirmation> {
    let document_id = item
        .document_id
        .ok_or_else(|| Error::Review("this item names no export".into()))?;
    let Ok(export) = item.payload["export_birth_date"]
        .as_str()
        .unwrap_or_default()
        .parse::<NaiveDate>()
    else {
        return Err(Error::Review("this item names no birth dates".into()));
    };
    if seen.export != export {
        return Err(Error::Review(BIRTH_DATE_CHANGED.into()));
    }
    // An accepted review item already holds this row FOR UPDATE through its move plan; taking it again
    // in the same mode keeps the review lock order.
    if !lock_document(&mut *conn, document_id, RowMode::Update).await?.taken() {
        return Err(Error::Review("this export is no longer on a profile".into()));
    }
    let row: Option<(Option<Uuid>, Uuid, String)> =
        sqlx::query_as("select profile_id, household_id, status from document where id = $1")
            .bind(document_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((Some(profile_id), household_id, status)) = row else {
        return Err(Error::Review("this export is no longer on a profile".into()));
    };
    if status != "active" || Some(profile_id) != item.profile_id {
        return Err(Error::Review(
            "this export was removed or moved to another profile".into(),
        ));
    }
    let current: Option<NaiveDate> = sqlx::query_scalar("select birth_date from profile where id = $1")
        .bind(profile_id)
        .fetch_one(&mut *conn)
        .await?;
    let recorded = match check_birth_date(Some(export), current) {
        BirthDateCheck::OneDayOff { profile: now, .. } if now == seen.profile => Some(seen),
        BirthDateCheck::Matched | BirthDateCheck::Missing => None,
        _ => return Err(Error::Review(BIRTH_DATE_CHANGED.into())),
    };
    if let Some(pair) = recorded {
        sqlx::query("update document set flags = flags || jsonb_build_object($2::text, $3::jsonb) where id = $1")
            .bind(document_id)
            .bind(BIRTH_DATE_FLAG)
            .bind(json!({
                "export": pair.export.to_string(),
                "profile": pair.profile.to_string(),
                "by": user_id,
                "item": item.id,
            }))
            .execute(&mut *conn)
            .await?;
    }
    let job = crate::retract::queue_after(
        conn,
        "import.apple_health",
        &format!("import.apple_health:{document_id}:{profile_id}"),
        &json!({
            "document_id": document_id.to_string(),
            "profile_id": profile_id.to_string(),
            "household_id": household_id.to_string(),
        }),
    )
    .await?;
    Ok(Confirmation { recorded, job })
}

/// The pair that accepting `item` recorded on its export, read back from the document: what an audit
/// of the confirmation names. `None` when that accept recorded nothing (nothing was left to confirm, or
/// the export moved to another profile instead).
pub async fn recorded_by(
    conn: &mut PgConnection,
    item: &ownhealth_core::review::ReviewItem,
) -> Result<Option<BirthDates>> {
    let Some(document_id) = item.document_id else {
        return Ok(None);
    };
    let flag = sqlx::query_scalar::<_, Option<Value>>("select flags -> $2 from document where id = $1")
        .bind(document_id)
        .bind(BIRTH_DATE_FLAG)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
    let me = item.id.to_string();
    let Some(flag) = flag.filter(|f| f["item"].as_str() == Some(me.as_str())) else {
        return Ok(None);
    };
    let date = |key: &str| flag[key].as_str().and_then(|s| s.parse::<NaiveDate>().ok());
    Ok(date("export")
        .zip(date("profile"))
        .map(|(export, profile)| BirthDates { export, profile }))
}

/// After a confirmation refused with [`BIRTH_DATE_CHANGED`]: write the profile's current birth date
/// on the still-open item, so the owner is asked about the dates as they are now. When the two dates
/// are now two or more days apart, the item's reason becomes [`BIRTH_DATE_FAR_REASON`]: no
/// confirmation of that pair can succeed, so the review page offers only discarding the export. A
/// later refresh back to one day apart makes it confirmable again. Run it under the same profile lock
/// as the refused confirmation. Returns whether the item changed.
pub async fn refresh_birth_date_hold(
    conn: &mut PgConnection,
    item: &ownhealth_core::review::ReviewItem,
) -> Result<bool> {
    let Some(profile_id) = item.profile_id else {
        return Ok(false);
    };
    let current: Option<Option<NaiveDate>> = sqlx::query_scalar("select birth_date from profile where id = $1")
        .bind(profile_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(Some(now)) = current else {
        return Ok(false);
    };
    let export = item.payload["export_birth_date"]
        .as_str()
        .and_then(|s| s.parse::<NaiveDate>().ok());
    let reason = match check_birth_date(export, Some(now)) {
        BirthDateCheck::Mismatch => BIRTH_DATE_FAR_REASON,
        _ => BIRTH_DATE_REASON,
    };
    let changed = sqlx::query(
        "update review_item set payload = jsonb_set(payload, '{profile_birth_date}', to_jsonb($2::text)), \
         reasons = array_append(array_remove(array_remove(reasons, $4), $5), $3) \
         where id = $1 and status = 'open' \
         and (payload->>'profile_birth_date' is distinct from $2 or not $3 = any(reasons))",
    )
    .bind(item.id)
    .bind(now.to_string())
    .bind(reason)
    .bind(BIRTH_DATE_REASON)
    .bind(BIRTH_DATE_FAR_REASON)
    .execute(&mut *conn)
    .await?;
    Ok(changed.rows_affected() > 0)
}

/// The summary of a complete import that the document keeps, if it has one.
fn imported(flags: &Value) -> Option<&Value> {
    flags.get("import").filter(|d| crate::py::truthy(Some(d)))
}

/// Whether an ECG of the file `sha` left `profile_id` together with an export, by a retraction or a move. One
/// that a person withdrew on its own has no such flag. One that they moved away is on the other profile.
async fn ecg_left_with_an_export(conn: &mut PgConnection, profile_id: Uuid, sha: &str) -> Result<bool> {
    // what filing the file would find
    let filed: Vec<Uuid> = sqlx::query_scalar(review_locks::DOCUMENTS_FOR_FILES)
        .bind(profile_id)
        .bind(&[sha][..])
        .fetch_all(&mut *conn)
        .await?;
    Ok(sqlx::query_scalar(
        "select exists (select 1 from document where id = any($1) and status = 'retracted' \
         and flags ? $2)",
    )
    .bind(&filed)
    .bind(LEFT_WITH_EXPORT)
    .fetch_one(conn)
    .await?)
}

fn not_assigned_or_retracted(document_id: Uuid) -> ImportSummary {
    let mut summary = ImportSummary::new(document_id.to_string());
    summary.reasons.insert("not_assigned_or_retracted".into(), 1);
    summary
}

/// A stored export as its job reads it before the import's transaction ([`read_stored_export`]).
pub(crate) struct StoredExport {
    /// The profile that had the export then.
    profile_id: Uuid,
    parsed: Result<ParsedExport>,
}

/// Read the stored export `document_id` before its import's transaction, and let `recordings` hold the files that
/// the import stores beside it. The hold is committed on a connection of its own, so this comes before the
/// transaction: an import never waits for a second connection. `None` when nothing is to read: the export is
/// imported, gone, or not on `queued_profile`. The import looks again under its locks.
pub(crate) async fn read_stored_export(
    pool: &sqlx::PgPool,
    blobs: &BlobStore,
    document_id: Uuid,
    queued_profile: Option<Uuid>,
    recordings: &mut ImportHold<'_>,
) -> Result<Option<StoredExport>> {
    let stored: Option<(Uuid, Uuid, String, Value)> = sqlx::query_as(
        "select household_id, profile_id, encode(blob_sha256, 'hex'), flags from document \
         where id = $1 and status = 'active' and profile_id is not null and ($2::uuid is null or profile_id = $2)",
    )
    .bind(document_id)
    .bind(queued_profile)
    .fetch_optional(pool)
    .await?;
    let Some((household, profile_id, sha, flags)) = stored else {
        return Ok(None);
    };
    if imported(&flags).is_some() {
        return Ok(None);
    }
    let parsed = parse_export(blobs, BlobOwner::Profile(profile_id), &sha).await;
    if let Ok(parsed) = &parsed {
        recordings.cover(household, profile_id, &parsed.recordings()).await?;
    }
    Ok(Some(StoredExport { profile_id, parsed }))
}

/// Import the stored export `document_id` in the caller's transaction, without a hold: the files it stores stay on
/// disk when the caller rolls back. A job uses [`import_stored_export`].
pub async fn import_apple_health(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
) -> Result<ImportSummary> {
    import_document(conn, blobs, document_id, None, None).await
}

/// The import that a job runs of a stored export: `read` is what [`read_stored_export`] gave, and `held` the hold
/// it took.
pub(crate) async fn import_stored_export(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    queued_profile: Option<Uuid>,
    read: Option<StoredExport>,
    held: Option<&Hold>,
) -> Result<ImportSummary> {
    import_document(conn, blobs, document_id, queued_profile, Some((read, held))).await
}

async fn import_document(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    queued_profile: Option<Uuid>,
    job: Option<(Option<StoredExport>, Option<&Hold>)>,
) -> Result<ImportSummary> {
    let pre: Option<(Option<Uuid>, String, String, Value)> =
        sqlx::query_as("select profile_id, status, encode(blob_sha256, 'hex'), flags from document where id = $1")
            .bind(document_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((profile_id, status, sha, flags)) = pre else {
        return Ok(not_assigned_or_retracted(document_id));
    };
    if status != "active" || queued_profile.is_some() && profile_id != queued_profile {
        return Ok(not_assigned_or_retracted(document_id));
    }
    let profile_id = profile_id.ok_or_else(|| Error::Invalid("the document has no profile".into()))?;
    if imported(&flags).is_some() {
        // Only the locks make this answer safe: a retraction of another export can be about to clear the mark.
        // It counts on this job to read the file after it, and queues no other one.
        let mut look = conn.begin().await?;
        ownhealth_core::access::lock_profile_for_update(&mut look, profile_id).await?;
        if !lock_document(&mut look, document_id, RowMode::Update).await?.taken() {
            return Ok(not_assigned_or_retracted(document_id));
        }
        let current: Option<Value> =
            sqlx::query_scalar("select flags from document where id = $1 and profile_id = $2 and status = 'active'")
                .bind(document_id)
                .bind(profile_id)
                .fetch_optional(&mut *look)
                .await?;
        let Some(current) = current else {
            return Ok(not_assigned_or_retracted(document_id));
        };
        if let Some(done) = imported(&current) {
            look.commit().await?;
            return Ok(fhir::repeat_of(done));
        }
        // the mark is gone: let the locks go, because the file is read without them
        look.rollback().await?;
    }
    let of_job = job.is_some();
    // Parse the ZIP before taking the profile lock so the lock covers only database writes.
    let (read, held) = match job {
        Some((Some(read), held)) if read.profile_id == profile_id => (Some(read.parsed), held),
        _ => (None, None),
    };
    let unheld = of_job && read.is_none();
    let parsed = match read {
        Some(parsed) => parsed,
        None => parse_export(blobs, BlobOwner::Profile(profile_id), &sha).await,
    };
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(err) => {
            let cur: Option<(Option<Uuid>, String)> =
                sqlx::query_as("select profile_id, status from document where id = $1")
                    .bind(document_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            if cur != Some((Some(profile_id), "active".to_string())) {
                return Ok(not_assigned_or_retracted(document_id));
            }
            return Err(err);
        }
    };
    // a relative among the clinical records may publish shared family history: the history head
    // comes before the profile then (#305 review round 4)
    let locked = if parsed.carries_relatives() {
        crate::jobs::lock_history_then_profile(&mut *conn, profile_id).await?
    } else {
        ownhealth_core::access::lock_profile_for_update(&mut *conn, profile_id).await?
    };
    if !locked {
        return Ok(not_assigned_or_retracted(document_id));
    }
    if unheld {
        // Read here because the export changed after the job looked: no hold keeps its recordings. A second reading
        // needs none. For a first one, the move or the upload that made the change queued a job of its own.
        let read_before: Option<bool> = sqlx::query_scalar("select flags ? 'apple_health' from document where id = $1")
            .bind(document_id)
            .fetch_optional(&mut *conn)
            .await?;
        if read_before != Some(true) {
            return Ok(not_assigned_or_retracted(document_id));
        }
    }
    import_apple_health_parsed(conn, blobs, document_id, profile_id, parsed, held).await
}

/// Apply a pre-parsed Apple Health export after the caller has acquired `profile_id`'s lock.
/// Locks the ECG files the import will file, the documents the profile holds for them and the export's
/// row in the lock order, then reads the row again, so a concurrent retraction, move, or duplicate
/// import stops cleanly before writing, and filing an ECG waits for no lock while the row is held.
/// `held` keeps the ECG files until the caller's transaction commits ([`ownhealth_core::blobs::ImportHold`]). Only a
/// second reading does without one: it writes only files that a retracted document of the profile still holds. The
/// first import of a stored export, after a move or a confirmed birth date, stores files that nothing else holds.
///
/// An export that was imported before and lost its summary is read a second time, because another export left the
/// profile and took what both hold (`retract::reimport_kind`). That run stores readings and brings back ECGs and
/// clinical records that left with an export. A record that a person withdrew, corrected or dismissed stays as they
/// left it ([`fhir::import_resources_again`]). It does not compare the birth date again: the first import did, and the
/// document keeps what it found.
pub(crate) async fn import_apple_health_parsed(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    locked_profile_id: Uuid,
    mut parsed: ParsedExport,
    held: Option<&Hold>,
) -> Result<ImportSummary> {
    // the digests taken while staging: no read of the spool while the profile is locked
    let ecg_files: Vec<String> = parsed.ecgs.iter().map(|(_, _, _, sha)| sha.clone()).collect();
    if !review_locks::lock_export_with_files(&mut *conn, document_id, locked_profile_id, &ecg_files).await? {
        return Ok(not_assigned_or_retracted(document_id));
    }
    // locked from here on, the hold's jobs cannot start before this transaction ends
    if let Some(held) = held
        && !held.lock_waiting(&mut *conn).await?
    {
        return Err(Error::Lifecycle(
            "the hold of the recordings ended before they were stored; the import runs again".into(),
        ));
    }
    let locked: Option<(Option<Uuid>, Uuid, String, String, Value, bool)> = sqlx::query_as(
        "select profile_id, household_id, status, encode(blob_sha256, 'hex'), flags, \
         coalesce(identity_match = 'matched', false) from document where id = $1",
    )
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((cur_profile_id, household_id, cur_status, sha, cur_flags, was_matched)) = locked else {
        return Ok(not_assigned_or_retracted(document_id));
    };
    if cur_status != "active" || cur_profile_id != Some(locked_profile_id) {
        return Ok(not_assigned_or_retracted(document_id));
    }
    if let Some(done) = imported(&cur_flags) {
        return Ok(fhir::repeat_of(done));
    }
    // a retraction or a move of this export clears both marks, so its next import is a first one
    let again = cur_flags.get("apple_health").is_some();
    let profile = get_profile(&mut *conn, locked_profile_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("unknown profile {locked_profile_id}")))?;
    let mut summary = ImportSummary::new(document_id.to_string());
    let identity = match check_birth_date(parsed.info.birth_date, profile.birth_date) {
        _ if again => None,
        BirthDateCheck::Matched => Some("matched"),
        BirthDateCheck::Missing => Some("missing"),
        BirthDateCheck::Mismatch => {
            return Err(Error::Upload(format!(
                "the export's birth date does not match profile '{}': import it into the right profile",
                profile.slug
            )));
        }
        BirthDateCheck::OneDayOff {
            export,
            profile: on_profile,
        } => {
            if birth_date_confirmed(&cur_flags, export, on_profile) {
                // the owner said this export is theirs: as good as a matching date
                Some("matched")
            } else {
                hold_for_birth_date(&mut *conn, household_id, profile.id, document_id, export, on_profile).await?;
                summary.queued = 1;
                summary.reasons.insert(BIRTH_DATE_REASON.into(), 1);
                return Ok(summary);
            }
        }
    };
    let sources = stage_parsed_samples(&mut *conn, profile.id, &parsed).await?;
    let staged = parsed.staged;
    let inserted = commit_samples(&mut *conn, profile.id, document_id).await?;
    if !parsed.metrics.is_empty() {
        let metrics: Vec<String> = parsed.metrics.iter().cloned().collect();
        let sources: Vec<i16> = sources.values().copied().collect::<BTreeSet<_>>().into_iter().collect();
        wearables::recompute_rollups(&mut *conn, profile.id, Some(&metrics), Some(&sources)).await?;
    }
    if inserted > 0 {
        // the citation for these samples: get_trend and the dashboard name this export
        let src = SrcIn {
            profile_id: Some(profile.id),
            document_id: Some(document_id),
            import_ref: Some(format!("export.xml#{document_id}")),
            label: Some("Apple Health export".into()),
            ..SrcIn::new("apple_health")
        }
        .validate()?;
        ensure_src(&mut *conn, &SrcRef::New(src), Some(profile.id)).await?;
    }
    summary.accepted += inserted;
    summary.skipped += staged - inserted;
    if staged - inserted > 0 {
        summary.reasons.insert("duplicate".into(), staged - inserted);
    }

    if !parsed.entries.is_empty() {
        let key = DigestKey::AppleHealth.of(&sha);
        let (entries, label) = (&parsed.entries, "Apple Health");
        let (s, _) = if again {
            // what the first import found: a record from a file that it could not match waits for a person
            let known = if was_matched { "matched" } else { "missing" };
            fhir::import_resources_again(&mut *conn, entries, &profile, document_id, &key, Some(known), label).await?
        } else {
            fhir::import_resources(&mut *conn, entries, &profile, document_id, &key, identity, label).await?
        };
        summary.accepted += s.accepted;
        summary.queued += s.queued;
        summary.skipped += s.skipped;
        for (k, v) in s.reasons {
            *summary.reasons.entry(k).or_default() += v;
        }
    }

    drop(std::mem::take(&mut parsed.entries));
    if !parsed.ecgs.is_empty() {
        use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
        let mut spool = tokio::fs::File::open(parsed.ecg_file.path()).await?;
        for (name, offset, len, sha) in &parsed.ecgs {
            if again && !ecg_left_with_an_export(&mut *conn, profile.id, sha).await? {
                continue;
            }
            let mut data = vec![0; *len];
            spool.seek(std::io::SeekFrom::Start(*offset)).await?;
            spool.read_exact(&mut data).await?;
            store_ecg(&mut *conn, blobs, household_id, profile.id, name, &data, document_id).await?;
        }
        if let Some(held) = held {
            held.release(&mut *conn).await?;
        }
    }

    let not_imported: Map<String, Value> = parsed
        .info
        .not_imported
        .into_iter()
        .map(|(k, v)| (k, json!(v)))
        .collect();
    let details = json!({
        "samples": inserted,
        "duplicates": staged - inserted,
        "metrics": parsed.metrics.iter().collect::<Vec<_>>(),
        "clinical_records": parsed.clinical_count,
        "ecg_documents": parsed.ecg_count,
        "not_imported": not_imported,
        "export_date": parsed.info.export_date,
    });
    sqlx::query(
        "update document set flags = flags || jsonb_build_object('apple_health', cast($1 as jsonb)) where id = $2",
    )
    .bind(&details)
    .bind(document_id)
    .execute(&mut *conn)
    .await?;
    fhir::mark_imported(conn, document_id, &summary, identity).await?;
    Ok(summary)
}

pub async fn rebuild_rollups(conn: &mut PgConnection, profile_id: Uuid, metric: Option<&str>) -> Result<i64> {
    let metrics: Option<Vec<String>> = metric.map(|m| vec![m.to_string()]);
    wearables::recompute_rollups(conn, profile_id, metrics.as_deref(), None).await
}

// ------------------------------------------------------------------ samples ----

/// Stream pre-parsed samples into the temp table in COPY batches.
async fn stage_parsed_samples(
    conn: &mut PgConnection,
    profile_id: Uuid,
    parsed: &ParsedExport,
) -> Result<BTreeMap<String, i16>> {
    sqlx::query(
        "create temp table if not exists ah_stage (metric text, t timestamptz, t_end timestamptz, v real, \
         tz smallint, source_id smallint) on commit drop",
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query("truncate ah_stage").execute(&mut *conn).await?;
    let mut sources: BTreeMap<String, i16> = BTreeMap::new();
    let mut device_source_ids: Vec<i16> = Vec::with_capacity(parsed.devices.len());
    for device in &parsed.devices {
        let id = wearables::source_id(&mut *conn, profile_id, PROVIDER, Some(device), None).await?;
        sources.insert(device.clone(), id);
        device_source_ids.push(id);
    }
    if parsed.staged == 0 {
        return Ok(sources);
    }
    let file = tokio::fs::File::open(parsed.samples_file.path()).await?;
    let mut lines = tokio::io::BufReader::with_capacity(64 * 1024, file).lines();
    let mut text = String::with_capacity(BATCH * 96);
    let mut buffered = 0usize;
    while let Some(line) = lines.next_line().await? {
        let Some((prefix, idx_str)) = line.rsplit_once('\t') else {
            return Err(Error::Invalid("malformed staged Apple Health sample".into()));
        };
        let idx: usize = idx_str
            .parse()
            .map_err(|_| Error::Invalid("malformed staged Apple Health device index".into()))?;
        let sid = device_source_ids.get(idx).copied().unwrap_or_default();
        let _ = writeln!(text, "{prefix}\t{sid}");
        buffered += 1;
        if buffered >= BATCH {
            copy_text(&mut *conn, &mut text).await?;
            buffered = 0;
        }
    }
    if buffered > 0 {
        copy_text(&mut *conn, &mut text).await?;
    }
    Ok(sources)
}

async fn copy_text(conn: &mut PgConnection, text: &mut String) -> Result<()> {
    let mut cp = conn
        .copy_in_raw("copy ah_stage (metric, t, t_end, v, tz, source_id) from stdin")
        .await?;
    cp.send(std::mem::take(text).into_bytes()).await?;
    cp.finish().await?;
    Ok(())
}

fn copy_ts(t: &DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S%.6f+00").to_string()
}

fn copy_real(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v.is_infinite() {
        if v > 0.0 { "Infinity".into() } else { "-Infinity".into() }
    } else {
        format!("{v}")
    }
}

/// Move staged rows into wearable_sample, owned by this export. A re-import of the same samples
/// inserts nothing.
async fn commit_samples(conn: &mut PgConnection, profile_id: Uuid, document_id: Uuid) -> Result<i64> {
    let done = sqlx::query(
        "insert into wearable_sample (profile_id, metric, t, t_end, v, tz_offset_min, source_id, document_id) \
         select distinct on (metric, source_id, t) $1, metric, t, t_end, v, tz, source_id, $2 from ah_stage \
         order by metric, source_id, t on conflict do nothing",
    )
    .bind(profile_id)
    .bind(document_id)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() as i64)
}

// ---------------------------------------------------------- clinical, ECG ----

/// One ECG CSV as its own document, owned by the export that brought it (`flags.parent_document`),
/// so retracting or moving the export takes it along. An ECG document that already existed on its
/// own stays its own.
async fn store_ecg(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    household_id: Uuid,
    profile_id: Uuid,
    name: &str,
    data: &[u8],
    parent: Uuid,
) -> Result<()> {
    // lands under this transaction's write claim, held until the document row commits
    let (sha, _) =
        ownhealth_core::arrive::store_bytes(&mut *conn, blobs, BlobOwner::Profile(profile_id), data.to_vec()).await?;
    let filename = name.rsplit('/').next().unwrap_or(name);
    let r = create_document(
        &mut *conn,
        &NewDocument {
            filename: Some(filename),
            channel: "apple_health",
            doc_type: Some("ecg"),
            ..NewDocument::upload(household_id, Some(profile_id), &sha, "text/csv", data.len() as i64)
        },
    )
    .await?;
    if r.created || r.reactivated {
        sqlx::query(
            "update document set flags = flags || jsonb_build_object('parent_document', cast($1 as text)) where id = $2",
        )
        .bind(parent.to_string())
        .bind(r.id)
        .execute(&mut *conn)
        .await?;
    }
    let text = String::from_utf8_lossy(data);
    let mut recorded = None;
    for line in crate::py::splitlines(text.as_bytes()).into_iter().take(20) {
        let line = String::from_utf8_lossy(line);
        let (key, value) = line.split_once(',').unwrap_or((&line, ""));
        let key = key.trim().to_lowercase();
        if key == "recorded date" || key == "fecha de registro" {
            recorded = parse::parse_time(value.trim().trim_matches('"')).map(|(t, _)| t);
        }
    }
    if let Some(c) = recorded {
        sqlx::query("update document set collected_at = $1 where id = $2")
            .bind(c)
            .bind(r.id)
            .execute(conn)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ownhealth_core::storage::{Space, Spaces};

    use super::*;

    fn zip_of(files: &[(&str, usize)]) -> tempfile::NamedTempFile {
        let mut tmp = tempfile::NamedTempFile::new().unwrap_or_else(|e| panic!("{e}"));
        {
            let mut z = zip::ZipWriter::new(tmp.as_file_mut());
            let opts = zip::write::SimpleFileOptions::default();
            for (name, size) in files {
                z.start_file(*name, opts).unwrap_or_else(|e| panic!("{e}"));
                z.write_all(&vec![b'0'; *size]).unwrap_or_else(|e| panic!("{e}"));
            }
            z.finish().unwrap_or_else(|e| panic!("{e}"));
        }
        tmp
    }

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_zip_read_on_a_full_disk_is_no_unreadable_file() {
        let full = bad_zip(ZipError::Io(std::io::ErrorKind::StorageFull.into()));
        assert!(Full::of(&full).is_some(), "{full:?}");
        for other in [
            ZipError::Io(std::io::ErrorKind::UnexpectedEof.into()),
            ZipError::FileNotFound,
        ] {
            let words = other.to_string();
            assert!(matches!(bad_zip(other), Error::Invalid(m) if m == words));
        }
    }

    #[test]
    fn many_small_members_are_capped_in_total() {
        let sizes: BTreeMap<String, u64> = [("a".to_string(), 6), ("b".to_string(), 6)].into();
        assert!(check_sizes(&names(&["a", "b"]), &sizes, 10, 12).is_ok());
        match check_sizes(&names(&["a", "b"]), &sizes, 10, 11) {
            Err(Error::Upload(m)) => assert!(m.contains("together"), "{m}"),
            other => panic!("expected the total refusal, got {other:?}"),
        }
        match check_sizes(&names(&["a", "b"]), &sizes, 5, 100) {
            Err(Error::Upload(m)) => assert!(m.starts_with("a: over"), "{m}"),
            other => panic!("expected the size refusal, got {other:?}"),
        }
    }

    #[test]
    fn reads_count_the_inflated_bytes_against_the_total() {
        let tmp = zip_of(&[("a", 6), ("b", 6)]);
        let n = names(&["a", "b"]);
        let read = read_members(tmp.path(), &n, 10, 12).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(read.iter().map(|(_, d)| d.len()).sum::<usize>(), 12);
        match read_members(tmp.path(), &n, 10, 11) {
            Err(Error::Upload(m)) => assert!(m.contains("together"), "{m}"),
            other => panic!("expected the total refusal, got {other:?}"),
        }
        match read_members(tmp.path(), &n, 5, 100) {
            Err(Error::Upload(m)) => assert!(m.starts_with("a: over"), "{m}"),
            other => panic!("expected the size refusal, got {other:?}"),
        }
    }

    const MB: u64 = 1024 * 1024;

    fn spaces(temporary: u64, documents: u64, shared: bool) -> Spaces {
        Spaces {
            temporary: Space {
                volume: 1,
                free: temporary,
            },
            documents: Space {
                volume: if shared { 1 } else { 2 },
                free: documents,
            },
        }
    }

    /// Takes `room` bytes, then fails as a full disk or a full quota does.
    struct Filling {
        room: usize,
        kind: std::io::ErrorKind,
    }

    impl Write for Filling {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let n = data.len().min(self.room);
            if n == 0 {
                return Err(self.kind.into());
            }
            self.room -= n;
            Ok(n)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_spool_write_that_fills_the_disk_names_the_volume() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lock = File::open(dir.path())?;
        for (shared, volume) in [(true, Volume::Documents), (false, Volume::Temporary)] {
            let blobs = BlobStore::new(dir.path())?.with_spaces(move || spaces(1 << 40, 1 << 40, shared));
            for kind in [std::io::ErrorKind::StorageFull, std::io::ErrorKind::QuotaExceeded] {
                let mut space = SpoolSpace {
                    blobs: &blobs,
                    held: 0,
                    expected: 0,
                };
                let mut out = Filling { room: 10, kind };
                space.write(&mut out, &lock, b"12345678")?;
                let full = space
                    .write(&mut out, &lock, b"12345678")
                    .expect_err("no room for the second batch");
                assert_eq!(Full::of(&full), Some(Full::unmeasured(volume)), "{full:?}");
                assert_eq!(space.held, 8, "only what was written counts");
            }
        }
        Ok(())
    }

    /// The message of a batch that does not fit counts what the import gives back when it stops.
    #[test]
    fn a_batch_without_room_says_what_the_whole_import_needs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lock = File::open(dir.path())?;
        let blobs = BlobStore::new(dir.path())?.with_spaces(|| spaces(40 * MB, 40 * MB, true));
        for (expected, needed) in [(500 * MB, 500 * MB), (50 * MB, 141 * MB)] {
            let mut space = SpoolSpace {
                blobs: &blobs,
                held: 100 * MB,
                expected,
            };
            let mut out = Vec::<u8>::new();
            let full = space
                .write(&mut out, &lock, &vec![b'0'; 9 * MB as usize])
                .expect_err("9 MB do not fit in 8");
            assert_eq!(
                Full::of(&full).and_then(|f| f.room),
                Some(Room { needed, free: 140 * MB })
            );
            assert!(out.is_empty());
        }
        Ok(())
    }

    #[test]
    fn the_check_counts_the_copy_the_spools_and_the_documents() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let m = Members {
            export: 0,
            clinical: Vec::new(),
            ecg: Vec::new(),
            samples_bytes: 20 * MB,
            ecg_bytes: 3 * MB,
        };
        // copy 10 + samples 20 + ECG spool 3 + 32 kept free; the documents take the 3 of the ECGs
        for (free, documents, shared, short) in [
            (65, 35, false, None),
            (64, 35, false, Some((Volume::Temporary, 65, 64))),
            (65, 34, false, Some((Volume::Documents, 35, 34))),
            (68, 68, true, None),
            (67, 67, true, Some((Volume::Documents, 68, 67))),
        ] {
            let expected = short.map(|(volume, needed, free)| Full {
                volume,
                room: Some(Room {
                    needed: needed * MB,
                    free: free * MB,
                }),
            });
            let before = BlobStore::new(dir.path())?.with_spaces(move || spaces(free * MB, documents * MB, shared));
            let got = SpoolSpace::check(&before, &m, 10 * MB, 0).err();
            assert_eq!(got.as_ref().and_then(Full::of), expected, "{free} {documents} {shared}");
            // the same answer once the copy is on disk
            let documents = if shared { documents - 10 } else { documents };
            let after =
                BlobStore::new(dir.path())?.with_spaces(move || spaces((free - 10) * MB, documents * MB, shared));
            let got = SpoolSpace::check(&after, &m, 10 * MB, 10 * MB).err();
            assert_eq!(got.as_ref().and_then(Full::of), expected, "{free} {documents} {shared}");
        }
        Ok(())
    }

    /// The estimate stays under what the import really spools, or it would hold back one that fits.
    #[test]
    fn the_estimate_is_not_above_the_real_spool() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let blobs = BlobStore::new(dir.path())?;
        let zip = dir.path().join("synthetic.zip");
        synthetic::write_export_to(
            &mut File::create(&zip)?,
            &synthetic::ExportSpec {
                days: 5,
                hr_every_min: 5,
                ecg_count: 2,
                ..Default::default()
            },
        )?;
        let m = members(&mut open_zip(&zip)?)?;
        let parsed = parse_export_sync(
            &blobs,
            &zip,
            0,
            blobs.staging_path("copy-samples.tsv")?,
            blobs.staging_path("copy-ecg.csv")?,
            MAX_SAMPLE_SPOOL_BYTES,
        )?;
        let real = std::fs::metadata(parsed.samples_file.path())?.len();
        assert!(
            m.samples_bytes > 0 && m.samples_bytes <= real,
            "{} of {real}",
            m.samples_bytes
        );
        assert_eq!(m.ecg_bytes, std::fs::metadata(parsed.ecg_file.path())?.len());
        Ok(())
    }

    #[tokio::test]
    async fn apple_health_samples_temp_file_is_private_in_blob_tmp_and_swept() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let blobs = BlobStore::new(dir.path())?;
        let pid = Uuid::new_v4();
        let owner = BlobOwner::Profile(pid);
        let xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><HealthData><Record type=\"HKQuantityTypeIdentifierHeartRate\" sourceName=\"Watch\" unit=\"count/min\" startDate=\"2026-11-01 08:00:00 +0000\" endDate=\"2026-11-01 08:00:00 +0000\" value=\"64\"/></HealthData>";
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            z.start_file(
                "apple_health_export/export.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .map_err(unreadable)?;
            z.write_all(xml)?;
            z.finish().map_err(unreadable)?;
        }
        let sha = blobs.write_bytes(
            &ownhealth_core::blobs::Claim::unclaimed("test"),
            owner,
            &buf.into_inner(),
        )?;
        let parsed = parse_export(&blobs, owner, &sha).await?;
        let tmp_dir = dir.path().join("tmp");
        let path = parsed.samples_file.path().to_path_buf();
        assert!(
            path.starts_with(&tmp_dir),
            "samples temp file must sit inside blob store tmp dir, got {}",
            path.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "samples temp file must be 0600, got {mode:o}");
        }
        // An old copy held by a live import stays; an unlocked leftover from a killed worker is swept.
        let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_modified(two_hours_ago)?;
        let one_hour = std::time::Duration::from_secs(3600);
        assert_eq!(blobs.sweep_tmp(one_hour)?, 0, "live samples file must not be swept");
        let leftover = tmp_dir
            .join(path.file_name().expect("file name"))
            .with_file_name(format!(
                "{}-killed",
                path.file_name().expect("file name").to_string_lossy()
            ));
        std::fs::copy(&path, &leftover)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&leftover)?
            .set_modified(two_hours_ago)?;
        assert_eq!(blobs.sweep_tmp(one_hour)?, 1, "leftover samples file must be swept");
        drop(parsed);
        assert!(!path.exists(), "samples temp file must be removed on drop");
        Ok(())
    }

    #[tokio::test]
    async fn apple_health_temp_tsv_never_unlinked_by_concurrent_sweep() -> Result<()> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir()?;
        let blobs = BlobStore::new(dir.path())?;
        let pid = Uuid::new_v4();
        let owner = BlobOwner::Profile(pid);
        let xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><HealthData><Record type=\"HKQuantityTypeIdentifierHeartRate\" sourceName=\"Watch\" unit=\"count/min\" startDate=\"2026-11-01 08:00:00 +0000\" endDate=\"2026-11-01 08:00:00 +0000\" value=\"64\"/></HealthData>";
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            z.start_file(
                "apple_health_export/export.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .map_err(unreadable)?;
            z.write_all(xml)?;
            z.finish().map_err(unreadable)?;
        }
        let sha = blobs.write_bytes(
            &ownhealth_core::blobs::Claim::unclaimed("test"),
            owner,
            &buf.into_inner(),
        )?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sweeper = Arc::clone(&stop);
        let sweep_blobs = blobs.clone();
        let tmp_dir = dir.path().join("tmp");
        let sweeper = std::thread::spawn(move || {
            let one_hour = std::time::Duration::from_secs(3600);
            let two_hours_ago = std::time::SystemTime::now() - 2 * one_hour;
            while !stop_sweeper.load(Ordering::Relaxed) {
                // Age only published copies. The production age bound keeps fresh staging files.
                if let Ok(entries) = std::fs::read_dir(&tmp_dir) {
                    for entry in entries.flatten() {
                        if entry.file_name().to_string_lossy().starts_with("copy-ah-")
                            && let Ok(file) = std::fs::OpenOptions::new().write(true).open(entry.path())
                        {
                            let _ = file.set_modified(two_hours_ago);
                        }
                    }
                }
                let _ = sweep_blobs.sweep_tmp(one_hour);
            }
        });

        let missing = async {
            for _ in 0..80 {
                let parsed = parse_export(&blobs, owner, &sha).await?;
                let path = parsed.samples_file.path();
                if !path.is_file() {
                    return Ok::<_, Error>(Some(path.to_owned()));
                }
            }
            Ok(None)
        }
        .await;
        stop.store(true, Ordering::Relaxed);
        sweeper.join().expect("sweeper thread panicked");
        assert!(missing?.is_none(), "sweep_tmp unlinked a live Apple Health temp file");
        Ok(())
    }
}

#[cfg(test)]
mod birth_date_tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap_or_default()
    }

    #[test]
    fn the_same_birth_date_matches() {
        assert_eq!(
            check_birth_date(Some(d(2001, 3, 9)), Some(d(2001, 3, 9))),
            BirthDateCheck::Matched
        );
    }

    #[test]
    fn one_day_either_way_asks_the_owner() {
        for export in [d(2001, 3, 8), d(2001, 3, 10)] {
            assert_eq!(
                check_birth_date(Some(export), Some(d(2001, 3, 9))),
                BirthDateCheck::OneDayOff {
                    export,
                    profile: d(2001, 3, 9)
                }
            );
        }
        // across a month and a year end too
        assert!(matches!(
            check_birth_date(Some(d(2000, 12, 31)), Some(d(2001, 1, 1))),
            BirthDateCheck::OneDayOff { .. }
        ));
    }

    #[test]
    fn two_days_or_more_is_another_person() {
        for export in [d(2001, 3, 7), d(2001, 3, 11), d(2002, 3, 9)] {
            assert_eq!(
                check_birth_date(Some(export), Some(d(2001, 3, 9))),
                BirthDateCheck::Mismatch
            );
        }
    }

    #[test]
    fn a_missing_date_has_nothing_to_compare() {
        assert_eq!(check_birth_date(None, Some(d(2001, 3, 9))), BirthDateCheck::Missing);
        assert_eq!(check_birth_date(Some(d(2001, 3, 9)), None), BirthDateCheck::Missing);
        assert_eq!(check_birth_date(None, None), BirthDateCheck::Missing);
    }

    #[test]
    fn an_accept_names_the_dates_it_was_shown() -> Result<()> {
        let edits = json!({"birth_dates": {"export": "2001-03-08", "profile": "2001-03-09"}});
        assert_eq!(
            BirthDates::seen(Some(&edits))?,
            BirthDates {
                export: d(2001, 3, 8),
                profile: d(2001, 3, 9)
            }
        );
        for edits in [
            json!({}),
            json!({"birth_dates": {"export": "2001-03-08"}}),
            json!({"birth_dates": {"export": "2001-03-08", "profile": "9 March 2001"}}),
        ] {
            assert!(
                matches!(BirthDates::seen(Some(&edits)), Err(Error::Invalid(_))),
                "{edits}"
            );
        }
        assert!(BirthDates::seen(None).is_err());
        Ok(())
    }

    #[test]
    fn a_confirmation_holds_only_for_the_dates_it_names() {
        let flags = json!({"birth_date_confirmed": {"export": "2001-03-08", "profile": "2001-03-09"}});
        assert!(birth_date_confirmed(&flags, d(2001, 3, 8), d(2001, 3, 9)));
        // the profile's birth date changed since: ask again
        assert!(!birth_date_confirmed(&flags, d(2001, 3, 8), d(2001, 3, 7)));
        assert!(!birth_date_confirmed(&json!({}), d(2001, 3, 8), d(2001, 3, 9)));
    }
}

#[cfg(test)]
mod spool_tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn sample_spools_wait_for_the_shared_free_space_check_and_write() -> anyhow::Result<()> {
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let zip = dir.path().join("synthetic.zip");
        let staged = dir.path().join("copy-synthetic.tsv");
        synthetic::write_export_to(
            &mut File::create(&zip)?,
            &synthetic::ExportSpec {
                days: 1,
                ..Default::default()
            },
        )?;
        let blobs = BlobStore::new(dir.path())?;
        let writer = File::open(dir.path())?;
        writer.lock()?;
        let spool = staged.clone();
        let ecgs = dir.path().join("copy-synthetic-ecg.csv");
        let mut parse = tokio::task::spawn_blocking(move || {
            parse_export_sync(&blobs, &zip, 0, spool, ecgs, MAX_SAMPLE_SPOOL_BYTES)
        });
        // The spool exists before its writer performs the shared check. Its first batch cannot
        // land until the other writer releases the volume check.
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            while !staged.exists() && !parse.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::timeout(Duration::from_millis(100), &mut parse).await
        })
        .await;
        writer.unlock()?;
        let pending = result?;
        assert!(pending.is_err(), "a spool bypassed the shared write lock");
        assert!(parse.await??.staged > 0);
        Ok(())
    }

    #[test]
    fn sample_staging_rejects_an_export_beyond_its_disk_budget() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let zip = dir.path().join("synthetic.zip");
        let staged = dir.path().join("copy-synthetic.tsv");
        synthetic::write_export_to(
            &mut std::fs::File::create(&zip)?,
            &synthetic::ExportSpec {
                days: 1,
                ..Default::default()
            },
        )?;
        let ecgs = dir.path().join("copy-synthetic-ecg.csv");
        let blobs = BlobStore::new(dir.path())?;
        let result = parse_export_sync(&blobs, &zip, 0, staged.clone(), ecgs.clone(), 64);
        assert!(matches!(result, Err(Error::Upload(ref message)) if message.contains("sample spool")));
        assert!(!staged.exists(), "a rejected spool should be removed");
        let parsed = parse_export_sync(&blobs, &zip, 0, staged, ecgs, MAX_SAMPLE_SPOOL_BYTES)?;
        assert!(parsed.staged > 0, "the same export fits the normal budget");
        Ok(())
    }
}
