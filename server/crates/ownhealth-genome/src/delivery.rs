//! Genome deliveries (migration 1610): what a lab delivered for one sample, every file of it as an
//! immutable asset, and the imported genome datasets that came from it.
//!
//! One rule decides what a caller sees of an asset, on every surface ([`asset_withheld`]): raw files
//! (reads, alignments, call sets, indexes) need read:genome_raw; interpretations and reports follow
//! the sensitive-findings switch and the minor rule, like sensitive findings do. The UI, the REST
//! routes, MCP and the MCP source gate all call it.
//!
//! A delivery arrives as a manifest (`ownhealth.genome-delivery/v1`, [`Manifest`]). A file whose
//! sha256 OwnHealth already holds (a document of the profile, or a file of one of its genome datasets)
//! becomes a managed asset; a file under a configured root (`OWNHEALTH_GENOME_ROOTS`) a reference; any
//! other file is recorded as reported but unavailable. [`review_manifest`] explains all of that before
//! anything is written, and [`import_manifest`] writes it. Integrity checks run in the
//! `genome.verify_asset` job ([`crate::delivery_verify`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::provenance::{SrcIn, create_src};
use ownhealth_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::Gate;

pub const MANIFEST_SCHEMA: &str = "ownhealth.genome-delivery/v1";
pub const MAX_FILES: usize = 500;
pub const ASSAYS: [&str; 8] = [
    "wgs",
    "wes",
    "long_read",
    "vcf_only",
    "chip",
    "chip_imputed",
    "panel",
    "other",
];
pub const BUILDS: [&str; 4] = ["GRCh38", "GRCh37", "T2T-CHM13", "other"];
pub const PRECISIONS: [&str; 3] = ["day", "month", "year"];
pub const ROLES: [&str; 13] = [
    "raw_reads",
    "alignment",
    "alignment_index",
    "variant_calls",
    "variant_calls_index",
    "gvcf",
    "gvcf_index",
    "sites",
    "sites_index",
    "rerun_calls",
    "interpretation",
    "report",
    "other",
];
pub const STORAGE: [&str; 3] = ["managed", "reference", "unavailable"];
pub const VERIFICATION: [&str; 6] = [
    "unchecked",
    "verified",
    "size_mismatch",
    "checksum_mismatch",
    "missing",
    "unreachable",
];
/// A genome dataset's file name in an asset (`dataset_file`) and the column that holds its bytes.
pub const DATASET_FILES: [(&str, &str); 8] = [
    ("facts", "facts_blob"),
    ("vcf", "vcf_blob"),
    ("vcf_index", "tbi_blob"),
    ("coverage", "coverage_blob"),
    ("gvcf", "gvcf_blob"),
    ("gvcf_index", "gvcf_tbi_blob"),
    ("sites", "sites_blob"),
    ("sites_index", "sites_tbi_blob"),
];
/// The job that checks one asset's size and checksum.
pub const VERIFY_JOB: &str = "genome.verify_asset";

/// Which access rule an asset's role follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleClass {
    /// Reads, alignments, call sets and their indexes: they hold genotypes, so read:genome_raw.
    Raw,
    /// Interpretations and reports: they can name sensitive findings, so the sensitive switch and the
    /// minor rule.
    Interpretive,
}

pub fn role_class(role: &str) -> RoleClass {
    match role {
        "interpretation" | "report" => RoleClass::Interpretive,
        _ => RoleClass::Raw,
    }
}

/// Why a caller may not see one asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetWithheld {
    /// read:genome_raw is missing.
    Raw,
    /// The profile's sensitive-findings switch for this surface is off, or read:sensitive is missing.
    Sensitive,
    /// The profile is a minor's.
    Minor,
}

/// The one access rule for an asset, given the caller's genome gate on its surface. None: visible.
pub fn asset_withheld(role: &str, gate: &Gate) -> Option<AssetWithheld> {
    if !gate.genome {
        return Some(AssetWithheld::Raw);
    }
    match role_class(role) {
        RoleClass::Raw if !gate.raw => Some(AssetWithheld::Raw),
        RoleClass::Raw => None,
        RoleClass::Interpretive if gate.minor => Some(AssetWithheld::Minor),
        RoleClass::Interpretive if !gate.sensitive => Some(AssetWithheld::Sensitive),
        RoleClass::Interpretive => None,
    }
}

/// Withheld assets, counted, never described.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct WithheldCounts {
    pub raw: i64,
    pub sensitive: i64,
    pub minor_rule: i64,
}

impl WithheldCounts {
    pub fn count(&mut self, why: AssetWithheld) {
        match why {
            AssetWithheld::Raw => self.raw += 1,
            AssetWithheld::Sensitive => self.sensitive += 1,
            AssetWithheld::Minor => self.minor_rule += 1,
        }
    }
}

// ------------------------------------------------------------------ manifest ----

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: String,
    pub subject: ManifestSubject,
    pub delivery: ManifestDelivery,
    #[serde(default)]
    pub files: Vec<ManifestFile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestSubject {
    pub sample_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestDelivery {
    pub supplier: String,
    pub assay: String,
    pub build: String,
    /// `YYYY-MM-DD`, `YYYY-MM` or `YYYY`: the precision follows the form.
    #[serde(default)]
    pub received_on: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub source_ref: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestFile {
    /// Unique within the manifest; `parent` names another file's key.
    pub key: String,
    pub role: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub size: Option<i64>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    /// A file stored outside OwnHealth: a configured root and a path relative to it.
    #[serde(default)]
    pub location: Option<ManifestLocation>,
    #[serde(default)]
    pub pipeline_version: Option<String>,
    #[serde(default)]
    pub reference_version: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestLocation {
    pub root: String,
    pub path: String,
}

/// The fields of one delivery revision, from a manifest, the owner or an approved proposal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeliveryFields {
    pub sample_id: String,
    pub assay: String,
    pub supplier: String,
    pub build: String,
    pub received_on: Option<NaiveDate>,
    pub received_precision: Option<String>,
    pub revision: Option<String>,
    pub source_ref: Option<String>,
}

/// The one check of a delivery or file text field, from a manifest, the owner or an agent's proposal:
/// 1 to `max` characters of plain text (no control character), trimmed.
pub fn bounded(field: &str, value: &str, max: usize) -> Result<String> {
    let v = value.trim();
    if v.is_empty() || v.chars().count() > max || v.chars().any(char::is_control) {
        return Err(Error::Invalid(format!(
            "{field} must be 1 to {max} characters of plain text"
        )));
    }
    Ok(v.to_string())
}

/// [`bounded`] for an optional field: absent or blank is None.
pub fn optional(field: &str, value: Option<&str>, max: usize) -> Result<Option<String>> {
    value
        .filter(|v| !v.trim().is_empty())
        .map(|v| bounded(field, v, max))
        .transpose()
}

/// `YYYY-MM-DD`, `YYYY-MM` or `YYYY` as a date (first day of the month or year) and its precision.
pub fn parse_received(value: &str) -> Result<(NaiveDate, &'static str)> {
    let bad = || Error::Invalid("received_on is YYYY-MM-DD, YYYY-MM or YYYY".into());
    let v = value.trim();
    let (date, precision) = match v.len() {
        10 => (NaiveDate::parse_from_str(v, "%Y-%m-%d").map_err(|_| bad())?, "day"),
        7 => (
            NaiveDate::parse_from_str(&format!("{v}-01"), "%Y-%m-%d").map_err(|_| bad())?,
            "month",
        ),
        4 => (
            NaiveDate::parse_from_str(&format!("{v}-01-01"), "%Y-%m-%d").map_err(|_| bad())?,
            "year",
        ),
        _ => return Err(bad()),
    };
    Ok((date, precision))
}

/// The received date as precise as it was given: `2026-03-14`, `2026-03` or `2026`.
pub fn received_text(on: Option<NaiveDate>, precision: Option<&str>) -> Option<String> {
    let on = on?;
    Some(match precision {
        Some("year") => on.format("%Y").to_string(),
        Some("month") => on.format("%Y-%m").to_string(),
        _ => on.format("%Y-%m-%d").to_string(),
    })
}

impl DeliveryFields {
    /// Every field checked: vocabulary, length, plain text.
    pub fn validate(self) -> Result<DeliveryFields> {
        if !ASSAYS.contains(&self.assay.as_str()) {
            return Err(Error::Invalid(format!("assay is one of {ASSAYS:?}")));
        }
        if !BUILDS.contains(&self.build.as_str()) {
            return Err(Error::Invalid(format!("build is one of {BUILDS:?}")));
        }
        if self.received_on.is_some() != self.received_precision.is_some()
            || self
                .received_precision
                .as_deref()
                .is_some_and(|p| !PRECISIONS.contains(&p))
        {
            return Err(Error::Invalid(format!(
                "received_precision is one of {PRECISIONS:?}, with received_on"
            )));
        }
        Ok(DeliveryFields {
            sample_id: bounded("sample_id", &self.sample_id, 120)?,
            supplier: bounded("supplier", &self.supplier, 200)?,
            revision: optional("revision", self.revision.as_deref(), 80)?,
            source_ref: optional("source_ref", self.source_ref.as_deref(), 200)?,
            ..self
        })
    }

    fn from_manifest(m: &Manifest) -> Result<DeliveryFields> {
        let (received_on, received_precision) = match m.delivery.received_on.as_deref().filter(|v| !v.is_empty()) {
            Some(v) => {
                let (d, p) = parse_received(v)?;
                (Some(d), Some(p.to_string()))
            }
            None => (None, None),
        };
        DeliveryFields {
            sample_id: m.subject.sample_id.clone(),
            assay: m.delivery.assay.clone(),
            supplier: m.delivery.supplier.clone(),
            build: m.delivery.build.clone(),
            received_on,
            received_precision,
            revision: m.delivery.revision.clone(),
            source_ref: m.delivery.source_ref.clone(),
        }
        .validate()
    }
}

pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A path relative to a root: no absolute path, no `..`, no backslash, no empty or control segment.
pub fn check_relative_path(path: &str) -> Result<&str> {
    let bad = || Error::Invalid("location.path is a path relative to its root, without '..'".into());
    if path.is_empty()
        || path.len() > 1000
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
    {
        return Err(bad());
    }
    if path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
        return Err(bad());
    }
    Ok(path)
}

/// The longest `location_ref` the database keeps (`genome_asset.location_ref`).
pub const LOCATION_REF_MAX: usize = 1024;

/// The `location_ref` of a file under a root, `<root>:<relative path>`, checked once for every caller:
/// a path relative to its root, and at most [`LOCATION_REF_MAX`] characters with the root's name.
pub fn location_ref(root: &str, path: &str) -> Result<String> {
    check_relative_path(path)?;
    let at = format!("{root}:{path}");
    let n = at.chars().count();
    if root.is_empty() || root.contains(':') || root.chars().any(char::is_control) || n > LOCATION_REF_MAX {
        return Err(Error::Invalid(format!(
            "location.root and location.path together are at most {} characters",
            LOCATION_REF_MAX - 1
        )));
    }
    Ok(at)
}

/// The stable opaque id of a file under a root: the same root and path always give the same id, and
/// the id says nothing about either.
pub fn storage_id(root: &str, path: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"ownhealth genome storage\0");
    h.update(root.as_bytes());
    h.update(b"\0");
    h.update(path.as_bytes());
    format!("gs_{}", &hex::encode(h.finalize())[..24])
}

/// The configured root of `name`, if any.
pub fn root_path<'a>(roots: &'a [(String, PathBuf)], name: &str) -> Option<&'a Path> {
    roots.iter().find(|(n, _)| n == name).map(|(_, p)| p.as_path())
}

/// One problem of a manifest that does not stop the import: shown on the review screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// One file of a reviewed manifest, with where its bytes are.
#[derive(Debug, Clone, Serialize)]
pub struct ReviewedFile {
    pub key: String,
    pub role: String,
    pub label: Option<String>,
    pub size: Option<i64>,
    pub sha256: Option<String>,
    pub parent: Option<String>,
    pub storage: &'static str,
    /// managed: "document" or "dataset".
    pub managed_by: Option<&'static str>,
    #[serde(skip)]
    pub document_id: Option<Uuid>,
    #[serde(skip)]
    pub dataset: Option<(Uuid, &'static str)>,
    /// reference: the root's name, and whether the file is there with the stated size.
    pub root: Option<String>,
    pub found: Option<bool>,
    pub size_matches: Option<bool>,
    #[serde(skip)]
    pub location_ref: Option<String>,
    pub pipeline_version: Option<String>,
    pub reference_version: Option<String>,
}

/// A genome dataset of the profile that a delivery can link.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct DatasetChoice {
    pub id: Uuid,
    pub assay: String,
    pub build: String,
    pub sample_id: String,
    pub status: String,
    pub imported_at: DateTime<Utc>,
    pub src_id: String,
    /// Same sample id, or one of the manifest's files is one of its files.
    #[sqlx(default)]
    pub suggested: bool,
}

/// What [`review_manifest`] found: nothing written yet.
#[derive(Debug, Clone, Serialize)]
pub struct ManifestReview {
    pub manifest_sha256: String,
    pub delivery: DeliveryFields,
    pub received_on: Option<String>,
    pub files: Vec<ReviewedFile>,
    pub datasets: Vec<DatasetChoice>,
    pub problems: Vec<Problem>,
}

/// Parse a manifest: a bad file is `Error::Invalid` naming the field.
pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest> {
    let m: Manifest = serde_json::from_slice(bytes)
        .map_err(|e| Error::Invalid(format!("the manifest is not a genome delivery manifest: {e}")))?;
    if m.schema != MANIFEST_SCHEMA {
        return Err(Error::Invalid(format!("schema must be {MANIFEST_SCHEMA}")));
    }
    if m.files.len() > MAX_FILES {
        return Err(Error::Invalid(format!("a manifest lists at most {MAX_FILES} files")));
    }
    let mut keys = HashSet::new();
    for f in &m.files {
        bounded("files[].key", &f.key, 120)?;
        if !keys.insert(f.key.as_str()) {
            return Err(Error::Invalid(format!("files[].key '{}' appears twice", f.key)));
        }
        if !ROLES.contains(&f.role.as_str()) {
            return Err(Error::Invalid(format!("files[{}].role is one of {ROLES:?}", f.key)));
        }
        if f.size.is_some_and(|s| s < 0) {
            return Err(Error::Invalid(format!("files[{}].size is a byte count", f.key)));
        }
        if f.sha256.as_deref().is_some_and(|s| !is_sha256_hex(s)) {
            return Err(Error::Invalid(format!(
                "files[{}].sha256 is 64 lower-case hex characters",
                f.key
            )));
        }
        if let Some(loc) = &f.location {
            location_ref(&loc.root, &loc.path)?;
            if f.size.is_none() || f.sha256.is_none() {
                return Err(Error::Invalid(format!(
                    "files[{}] has a location, so it needs size and sha256 to be checked",
                    f.key
                )));
            }
        }
        optional("files[].label", f.label.as_deref(), 200)?;
        optional("files[].pipeline_version", f.pipeline_version.as_deref(), 120)?;
        optional("files[].reference_version", f.reference_version.as_deref(), 120)?;
    }
    for f in &m.files {
        if let Some(p) = &f.parent
            && (p == &f.key || !keys.contains(p.as_str()))
        {
            return Err(Error::Invalid(format!("files[{}].parent names no other file", f.key)));
        }
    }
    parent_order(&m.files)?;
    Ok(m)
}

/// Files ordered so a parent always comes before its children; a cycle is `Error::Invalid`.
fn parent_order(files: &[ManifestFile]) -> Result<Vec<usize>> {
    let index: HashMap<&str, usize> = files.iter().enumerate().map(|(i, f)| (f.key.as_str(), i)).collect();
    let mut order = Vec::with_capacity(files.len());
    let mut state = vec![0u8; files.len()]; // 0 new, 1 visiting, 2 done
    for start in 0..files.len() {
        let mut chain = Vec::new();
        let mut at = Some(start);
        while let Some(i) = at {
            match state[i] {
                2 => break,
                1 => return Err(Error::Invalid("files[].parent forms a cycle".into())),
                _ => {}
            }
            state[i] = 1;
            chain.push(i);
            at = files[i].parent.as_deref().and_then(|p| index.get(p).copied());
        }
        for i in chain.into_iter().rev() {
            state[i] = 2;
            order.push(i);
        }
    }
    Ok(order)
}

fn manifest_sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Where OwnHealth already holds bytes with this sha256 for the profile: a document, else a genome
/// dataset file.
pub async fn managed_holder(
    conn: &mut PgConnection,
    profile_id: Uuid,
    sha: &str,
) -> Result<Option<(Option<Uuid>, Option<(Uuid, &'static str)>)>> {
    let bytes = hex::decode(sha).map_err(|e| Error::Invalid(e.to_string()))?;
    let doc: Option<Uuid> = sqlx::query_scalar(
        "select id from document where profile_id = $1 and blob_sha256 = $2 and status = 'active' \
         order by created_at, id limit 1",
    )
    .bind(profile_id)
    .bind(&bytes)
    .fetch_optional(&mut *conn)
    .await?;
    if doc.is_some() {
        return Ok(Some((doc, None)));
    }
    for (file, column) in DATASET_FILES {
        let sql = format!(
            "select id from genome_dataset where profile_id = $1 and {column} = $2 and status <> 'retracted' \
             order by imported_at, id limit 1"
        );
        let found: Option<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(profile_id)
            .bind(&bytes)
            .fetch_optional(&mut *conn)
            .await?;
        if let Some(id) = found {
            return Ok(Some((None, Some((id, file)))));
        }
    }
    Ok(None)
}

/// The genome datasets of a profile a delivery can link (not retracted), newest first.
pub async fn dataset_choices(conn: &mut PgConnection, profile_id: Uuid) -> Result<Vec<DatasetChoice>> {
    Ok(sqlx::query_as(
        "select id, assay, build, sample_id, status, imported_at, src_id from genome_dataset \
         where profile_id = $1 and status <> 'retracted' order by imported_at desc, id",
    )
    .bind(profile_id)
    .fetch_all(conn)
    .await?)
}

/// Review a manifest for one profile: where each file is, which datasets it fits, and what looks
/// wrong. Reads file sizes under the configured roots; writes nothing.
pub async fn review_manifest(
    conn: &mut PgConnection,
    roots: &[(String, PathBuf)],
    profile_id: Uuid,
    bytes: &[u8],
) -> Result<ManifestReview> {
    let m = parse_manifest(bytes)?;
    let delivery = DeliveryFields::from_manifest(&m)?;
    let mut problems = Vec::new();
    let mut files = Vec::with_capacity(m.files.len());
    for f in &m.files {
        let mut r = ReviewedFile {
            key: f.key.clone(),
            role: f.role.clone(),
            label: optional("label", f.label.as_deref(), 200)?,
            size: f.size,
            sha256: f.sha256.clone(),
            parent: f.parent.clone(),
            storage: "unavailable",
            managed_by: None,
            document_id: None,
            dataset: None,
            root: None,
            found: None,
            size_matches: None,
            location_ref: None,
            pipeline_version: optional("pipeline_version", f.pipeline_version.as_deref(), 120)?,
            reference_version: optional("reference_version", f.reference_version.as_deref(), 120)?,
        };
        let holder = match (&f.sha256, f.size) {
            (Some(sha), Some(_)) => managed_holder(&mut *conn, profile_id, sha).await?,
            _ => None,
        };
        if let Some((doc, dataset)) = holder {
            r.storage = "managed";
            r.managed_by = Some(if doc.is_some() { "document" } else { "dataset" });
            r.document_id = doc;
            r.dataset = dataset;
        } else if let Some(loc) = &f.location {
            r.root = Some(loc.root.clone());
            match root_path(roots, &loc.root) {
                None => problems.push(Problem {
                    code: "unknown_root",
                    key: Some(f.key.clone()),
                }),
                Some(root) => {
                    r.storage = "reference";
                    r.location_ref = Some(location_ref(&loc.root, &loc.path)?);
                    let size = crate::delivery_verify::file_size(root, &loc.path).await;
                    r.found = Some(size.is_some());
                    r.size_matches = size.map(|s| Some(s as i64) == f.size);
                    if size.is_none() {
                        problems.push(Problem {
                            code: "file_missing",
                            key: Some(f.key.clone()),
                        });
                    } else if r.size_matches == Some(false) {
                        problems.push(Problem {
                            code: "size_mismatch",
                            key: Some(f.key.clone()),
                        });
                    }
                }
            }
        }
        files.push(r);
    }
    let mut datasets = dataset_choices(&mut *conn, profile_id).await?;
    let held: HashSet<Uuid> = files.iter().filter_map(|f| f.dataset.map(|(id, _)| id)).collect();
    for d in &mut datasets {
        d.suggested = d.sample_id == delivery.sample_id || held.contains(&d.id);
        if d.suggested && d.build != delivery.build {
            problems.push(Problem {
                code: "build_mismatch",
                key: None,
            });
        }
    }
    if !datasets.is_empty() && !datasets.iter().any(|d| d.sample_id == delivery.sample_id) {
        problems.push(Problem {
            code: "sample_not_in_datasets",
            key: None,
        });
    }
    let sha = manifest_sha(bytes);
    let again: bool = sqlx::query_scalar(
        "select exists (select 1 from genome_delivery where profile_id = $1 and manifest_sha256 = $2 \
         and status = 'current')",
    )
    .bind(profile_id)
    .bind(&sha)
    .fetch_one(&mut *conn)
    .await?;
    if again {
        problems.push(Problem {
            code: "already_imported",
            key: None,
        });
    }
    problems.dedup();
    let received_on = received_text(delivery.received_on, delivery.received_precision.as_deref());
    Ok(ManifestReview {
        manifest_sha256: sha,
        delivery,
        received_on,
        files,
        datasets,
        problems,
    })
}

/// Who writes a delivery: the person, or an approved proposal.
#[derive(Debug, Clone)]
pub struct Writer {
    pub actor_kind: &'static str,
    pub actor_id: Option<Uuid>,
    /// `import_ref` of the sources written.
    pub import_ref: String,
    pub src_kind: &'static str,
}

impl Writer {
    pub fn person(user: Option<Uuid>, import_ref: String) -> Writer {
        Writer {
            actor_kind: "user",
            actor_id: user,
            import_ref,
            src_kind: "manual",
        }
    }

    async fn src(&self, conn: &mut PgConnection, profile_id: Uuid, suffix: &str) -> Result<String> {
        create_src(
            conn,
            &SrcIn {
                actor_kind: self.actor_kind.into(),
                actor_id: self.actor_id,
                profile_id: Some(profile_id),
                import_ref: Some(format!("{}{suffix}", self.import_ref)),
                ..SrcIn::new(self.src_kind)
            },
        )
        .await
    }
}

/// The database clock (the transaction's start): one instant for every row a write touches, so a
/// revision leaves the current view exactly when its successor enters it.
async fn db_now(conn: &mut PgConnection) -> Result<DateTime<Utc>> {
    Ok(sqlx::query_scalar("select now()").fetch_one(conn).await?)
}

/// The one point-in-time rule of every delivery read: rows of `alias` valid at the timestamptz bind
/// `param`, or the current rows when it is null. Deliveries, files and dataset links all follow it.
fn valid_at(alias: &str, param: &str) -> String {
    ownhealth_core::lifecycle::visible_sql(alias, param)
}

/// Link datasets to a delivery lineage, replacing its links as of `at`: a link no longer wanted is
/// retired (kept for reads as of an earlier time), a new one recorded. Each must be a dataset of the
/// profile that is not retracted.
pub async fn set_dataset_links(
    conn: &mut PgConnection,
    profile_id: Uuid,
    lineage: Uuid,
    dataset_ids: &[Uuid],
    src_id: &str,
    at: DateTime<Utc>,
) -> Result<()> {
    let ok: i64 = sqlx::query_scalar(
        "select count(*) from genome_dataset where id = any($1) and profile_id = $2 and status <> 'retracted'",
    )
    .bind(dataset_ids)
    .bind(profile_id)
    .fetch_one(&mut *conn)
    .await?;
    let wanted: HashSet<Uuid> = dataset_ids.iter().copied().collect();
    if ok != wanted.len() as i64 {
        return Err(Error::Invalid(
            "dataset_ids names a genome dataset this profile does not have".into(),
        ));
    }
    let wanted: Vec<Uuid> = wanted.into_iter().collect();
    sqlx::query(
        "update genome_delivery_dataset set status = 'retracted', status_reason = 'unlinked', superseded_at = $4 \
         where delivery_id = $1 and profile_id = $2 and status = 'current' and not (dataset_id = any($3))",
    )
    .bind(lineage)
    .bind(profile_id)
    .bind(&wanted)
    .bind(at)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "insert into genome_delivery_dataset (delivery_id, dataset_id, profile_id, src_id, recorded_at) \
         select $1, x, $3, $4, $5 from unnest($2::uuid[]) x where not exists (select 1 from genome_delivery_dataset l \
         where l.delivery_id = $1 and l.dataset_id = x and l.status = 'current')",
    )
    .bind(lineage)
    .bind(&wanted)
    .bind(profile_id)
    .bind(src_id)
    .bind(at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Insert one revision. `prior`: the lineage and the revision this one supersedes (none for a first
/// revision, whose id is its lineage).
async fn insert_delivery(
    conn: &mut PgConnection,
    profile_id: Uuid,
    fields: &DeliveryFields,
    prior: Option<(Uuid, Uuid)>,
    manifest: Option<&str>,
    src_id: &str,
    at: DateTime<Utc>,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "insert into genome_delivery (id, lineage_id, profile_id, sample_id, assay, supplier, build, received_on, \
         received_precision, revision, source_ref, manifest_sha256, supersedes, src_id, recorded_at) \
         values ($1, coalesce($2, $1), $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(id)
    .bind(prior.map(|(lineage, _)| lineage))
    .bind(profile_id)
    .bind(&fields.sample_id)
    .bind(&fields.assay)
    .bind(&fields.supplier)
    .bind(&fields.build)
    .bind(fields.received_on)
    .bind(&fields.received_precision)
    .bind(&fields.revision)
    .bind(&fields.source_ref)
    .bind(manifest)
    .bind(prior.map(|(_, old)| old))
    .bind(src_id)
    .bind(at)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

/// Record a new delivery with its dataset links; returns its id (also its lineage id).
pub async fn add_delivery(
    conn: &mut PgConnection,
    profile_id: Uuid,
    fields: DeliveryFields,
    dataset_ids: &[Uuid],
    writer: &Writer,
) -> Result<(Uuid, String)> {
    let fields = fields.validate()?;
    let at = db_now(&mut *conn).await?;
    let src = writer.src(&mut *conn, profile_id, "").await?;
    let id = insert_delivery(&mut *conn, profile_id, &fields, None, None, &src, at).await?;
    set_dataset_links(&mut *conn, profile_id, id, dataset_ids, &src, at).await?;
    Ok((id, src))
}

/// The current revision of a delivery lineage, locked.
pub async fn lock_current(conn: &mut PgConnection, profile_id: Uuid, lineage: Uuid) -> Result<DeliveryRow> {
    sqlx::query_as(
        "select * from genome_delivery where lineage_id = $1 and profile_id = $2 and status = 'current' for update",
    )
    .bind(lineage)
    .bind(profile_id)
    .fetch_optional(conn)
    .await?
    .ok_or_else(|| Error::NotFound("No such genome delivery.".into()))
}

/// Correct a delivery: a new revision supersedes `revision_id`, which must still be current. With
/// `dataset_ids`, the links are replaced too. Returns the new revision's id.
pub async fn correct_delivery(
    conn: &mut PgConnection,
    profile_id: Uuid,
    revision_id: Uuid,
    fields: DeliveryFields,
    dataset_ids: Option<&[Uuid]>,
    reason: &str,
    writer: &Writer,
) -> Result<(Uuid, String)> {
    let fields = fields.validate()?;
    let lineage: Option<Uuid> =
        sqlx::query_scalar("select lineage_id from genome_delivery where id = $1 and profile_id = $2")
            .bind(revision_id)
            .bind(profile_id)
            .fetch_optional(&mut *conn)
            .await?;
    let lineage = lineage.ok_or_else(|| Error::NotFound("No such genome delivery.".into()))?;
    let old = lock_current(&mut *conn, profile_id, lineage).await?;
    if old.id != revision_id {
        return Err(Error::Lifecycle("This delivery changed since it was read.".into()));
    }
    let at = db_now(&mut *conn).await?;
    sqlx::query(
        "update genome_delivery set status = 'superseded', status_reason = $2, superseded_at = $3 where id = $1",
    )
    .bind(old.id)
    .bind(reason)
    .bind(at)
    .execute(&mut *conn)
    .await?;
    let src = writer.src(&mut *conn, profile_id, "").await?;
    let id = insert_delivery(
        &mut *conn,
        profile_id,
        &fields,
        Some((lineage, old.id)),
        old.manifest_sha256.as_deref(),
        &src,
        at,
    )
    .await?;
    if let Some(ids) = dataset_ids {
        set_dataset_links(&mut *conn, profile_id, lineage, ids, &src, at).await?;
    }
    Ok((id, src))
}

/// Retract a delivery by the id of its current revision (`revision_id`); an older revision's id is
/// `Error::Lifecycle`, as for a correction. It leaves the current view now (`superseded_at`).
pub async fn retract_delivery(
    conn: &mut PgConnection,
    profile_id: Uuid,
    revision_id: Uuid,
    reason: &str,
) -> Result<()> {
    let n = sqlx::query(
        "update genome_delivery set status = 'retracted', status_reason = $3, superseded_at = now() \
         where id = $1 and profile_id = $2 and status = 'current'",
    )
    .bind(revision_id)
    .bind(profile_id)
    .bind(reason)
    .execute(conn)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(Error::Lifecycle("This delivery changed since it was read.".into()));
    }
    Ok(())
}

/// A new asset of a delivery lineage.
#[derive(Debug, Clone, Default)]
pub struct NewAsset {
    pub role: String,
    pub label: Option<String>,
    pub parent_asset_id: Option<Uuid>,
    pub byte_size: Option<i64>,
    pub sha256: Option<String>,
    pub document_id: Option<Uuid>,
    pub dataset: Option<(Uuid, String)>,
    /// `(root, relative path)` under OWNHEALTH_GENOME_ROOTS.
    pub location: Option<(String, String)>,
    pub pipeline_version: Option<String>,
    pub reference_version: Option<String>,
}

impl NewAsset {
    fn storage(&self) -> &'static str {
        if self.document_id.is_some() || self.dataset.is_some() {
            "managed"
        } else if self.location.is_some() {
            "reference"
        } else {
            "unavailable"
        }
    }
}

/// Add one asset to a current delivery lineage. A parent must be a current asset of the same
/// delivery; a document must be an active document of the profile holding exactly these bytes, and a
/// dataset file a file of a genome dataset of the profile (not retracted) holding exactly these bytes.
pub async fn add_asset(
    conn: &mut PgConnection,
    profile_id: Uuid,
    lineage: Uuid,
    asset: &NewAsset,
    src_id: &str,
) -> Result<Uuid> {
    if !ROLES.contains(&asset.role.as_str()) {
        return Err(Error::Invalid(format!("role is one of {ROLES:?}")));
    }
    let label = optional("label", asset.label.as_deref(), 200)?;
    let pipeline_version = optional("pipeline_version", asset.pipeline_version.as_deref(), 120)?;
    let reference_version = optional("reference_version", asset.reference_version.as_deref(), 120)?;
    if asset.document_id.is_some() && asset.dataset.is_some() {
        return Err(Error::Invalid(
            "a file is held by a document or a dataset, not both".into(),
        ));
    }
    if asset.sha256.as_deref().is_some_and(|s| !is_sha256_hex(s)) || asset.byte_size.is_some_and(|s| s < 0) {
        return Err(Error::Invalid(
            "sha256 is 64 lower-case hex characters and size a byte count".into(),
        ));
    }
    let live: bool = sqlx::query_scalar(
        "select exists (select 1 from genome_delivery where lineage_id = $1 and profile_id = $2 and status = 'current')",
    )
    .bind(lineage)
    .bind(profile_id)
    .fetch_one(&mut *conn)
    .await?;
    if !live {
        return Err(Error::NotFound("No such genome delivery.".into()));
    }
    if let Some(parent) = asset.parent_asset_id {
        let ok: bool = sqlx::query_scalar(
            "select exists (select 1 from genome_asset where id = $1 and delivery_id = $2 and profile_id = $3 \
             and status = 'current')",
        )
        .bind(parent)
        .bind(lineage)
        .bind(profile_id)
        .fetch_one(&mut *conn)
        .await?;
        if !ok {
            return Err(Error::Invalid("parent names no current file of this delivery".into()));
        }
    }
    if let Some(doc) = asset.document_id {
        let sha: Option<Vec<u8>> = sqlx::query_scalar(
            "select blob_sha256 from document where id = $1 and profile_id = $2 and status = 'active'",
        )
        .bind(doc)
        .bind(profile_id)
        .fetch_optional(&mut *conn)
        .await?;
        let sha = sha.ok_or_else(|| Error::Invalid("document_id names no document of this profile".into()))?;
        if asset.sha256.as_deref() != Some(hex::encode(sha).as_str()) {
            return Err(Error::Invalid("sha256 differs from the document's bytes".into()));
        }
    }
    if let Some((dataset, file)) = &asset.dataset {
        let column = DATASET_FILES
            .iter()
            .find(|(f, _)| f == file)
            .map(|(_, c)| *c)
            .ok_or_else(|| Error::Invalid(format!("dataset_file is one of {:?}", DATASET_FILES.map(|(f, _)| f))))?;
        let sha = asset
            .sha256
            .as_deref()
            .ok_or_else(|| Error::Invalid("a stored file needs size and sha256".into()))?;
        let bytes = hex::decode(sha).map_err(|e| Error::Invalid(e.to_string()))?;
        let held: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select exists (select 1 from genome_dataset where id = $1 and profile_id = $2 \
             and status <> 'retracted' and {column} = $3)"
        )))
        .bind(dataset)
        .bind(profile_id)
        .bind(&bytes)
        .fetch_one(&mut *conn)
        .await?;
        if !held {
            return Err(Error::Invalid(
                "dataset names no genome dataset file of this profile with these bytes".into(),
            ));
        }
    }
    let storage = asset.storage();
    let (storage_id, location_ref) = match &asset.location {
        Some((root, path)) if storage == "reference" => (Some(storage_id(root, path)), Some(location_ref(root, path)?)),
        _ => (None, None),
    };
    if storage != "unavailable" && (asset.byte_size.is_none() || asset.sha256.is_none()) {
        return Err(Error::Invalid("a stored file needs size and sha256".into()));
    }
    let id: Uuid = sqlx::query_scalar(
        "insert into genome_asset (delivery_id, profile_id, role, label, parent_asset_id, byte_size, sha256, storage, \
         document_id, dataset_id, dataset_file, storage_id, location_ref, pipeline_version, reference_version, src_id) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16) returning id",
    )
    .bind(lineage)
    .bind(profile_id)
    .bind(&asset.role)
    .bind(&label)
    .bind(asset.parent_asset_id)
    .bind(asset.byte_size)
    .bind(&asset.sha256)
    .bind(storage)
    .bind(asset.document_id)
    .bind(asset.dataset.as_ref().map(|(id, _)| *id))
    .bind(asset.dataset.as_ref().map(|(_, f)| f.as_str()))
    .bind(storage_id)
    .bind(location_ref)
    .bind(&pipeline_version)
    .bind(&reference_version)
    .bind(src_id)
    .fetch_one(&mut *conn)
    .await?;
    if storage != "unavailable" {
        queue_verify(&mut *conn, profile_id, id).await?;
    }
    Ok(id)
}

/// Queue an integrity check of one asset (at most one waiting per asset).
pub async fn queue_verify(conn: &mut PgConnection, profile_id: Uuid, asset_id: Uuid) -> Result<bool> {
    let key = format!("{VERIFY_JOB}:{asset_id}");
    let queued = ownhealth_core::jobs::enqueue(
        conn,
        VERIFY_JOB,
        &json!({"asset_id": asset_id, "profile_id": profile_id}),
        ownhealth_core::jobs::EnqueueOptions {
            dedupe_key: Some(&key),
            ..Default::default()
        },
    )
    .await?;
    Ok(queued.is_some())
}

/// Retract one asset. Its row and checksum stay for the record.
pub async fn retract_asset(conn: &mut PgConnection, profile_id: Uuid, asset_id: Uuid, reason: &str) -> Result<()> {
    let n = sqlx::query(
        "update genome_asset set status = 'retracted', status_reason = $3, superseded_at = now() \
         where id = $1 and profile_id = $2 and status = 'current'",
    )
    .bind(asset_id)
    .bind(profile_id)
    .bind(reason)
    .execute(conn)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(Error::Lifecycle("This file changed since it was read.".into()));
    }
    Ok(())
}

/// Import a reviewed manifest: the delivery, every file in parent order, the chosen dataset links,
/// and an integrity check queued for every file OwnHealth can reach. The same manifest twice on one
/// profile is refused while its delivery is current. Returns the delivery id.
pub async fn import_manifest(
    conn: &mut PgConnection,
    roots: &[(String, PathBuf)],
    profile_id: Uuid,
    bytes: &[u8],
    dataset_ids: &[Uuid],
    actor_user: Option<Uuid>,
) -> Result<Uuid> {
    let review = review_manifest(&mut *conn, roots, profile_id, bytes).await?;
    if review.problems.iter().any(|p| p.code == "already_imported") {
        return Err(Error::Invalid(
            "this manifest is already imported for this profile".into(),
        ));
    }
    if let Some(p) = review.problems.iter().find(|p| p.code == "unknown_root") {
        return Err(Error::Invalid(format!(
            "files[{}].location.root is not a configured genome root",
            p.key.as_deref().unwrap_or_default()
        )));
    }
    let m = parse_manifest(bytes)?;
    let writer = Writer::person(actor_user, format!("genome-delivery:{}", review.manifest_sha256));
    let at = db_now(&mut *conn).await?;
    let src = writer.src(&mut *conn, profile_id, "").await?;
    let lineage = insert_delivery(
        &mut *conn,
        profile_id,
        &review.delivery,
        None,
        Some(&review.manifest_sha256),
        &src,
        at,
    )
    .await?;
    set_dataset_links(&mut *conn, profile_id, lineage, dataset_ids, &src, at).await?;
    let mut ids: BTreeMap<String, Uuid> = BTreeMap::new();
    for i in parent_order(&m.files)? {
        let f = &review.files[i];
        let asset = NewAsset {
            role: f.role.clone(),
            label: f.label.clone(),
            parent_asset_id: f.parent.as_ref().and_then(|p| ids.get(p).copied()),
            byte_size: f.size,
            sha256: f.sha256.clone(),
            document_id: f.document_id,
            dataset: f.dataset.map(|(id, file)| (id, file.to_string())),
            location: f
                .location_ref
                .as_deref()
                .and_then(|l| l.split_once(':'))
                .map(|(r, p)| (r.to_string(), p.to_string())),
            pipeline_version: f.pipeline_version.clone(),
            reference_version: f.reference_version.clone(),
        };
        let asset_src = writer.src(&mut *conn, profile_id, &format!("#{}", f.key)).await?;
        let id = add_asset(&mut *conn, profile_id, lineage, &asset, &asset_src).await?;
        ids.insert(f.key.clone(), id);
    }
    Ok(lineage)
}

// ------------------------------------------------------------------- reading ----

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeliveryRow {
    pub id: Uuid,
    pub lineage_id: Uuid,
    pub profile_id: Uuid,
    pub sample_id: String,
    pub assay: String,
    pub supplier: String,
    pub build: String,
    pub received_on: Option<NaiveDate>,
    pub received_precision: Option<String>,
    pub revision: Option<String>,
    pub source_ref: Option<String>,
    pub manifest_sha256: Option<String>,
    pub status: String,
    pub status_reason: Option<String>,
    pub supersedes: Option<Uuid>,
    pub superseded_at: Option<DateTime<Utc>>,
    pub src_id: String,
    pub recorded_at: DateTime<Utc>,
}

impl DeliveryRow {
    pub fn fields(&self) -> DeliveryFields {
        DeliveryFields {
            sample_id: self.sample_id.clone(),
            assay: self.assay.clone(),
            supplier: self.supplier.clone(),
            build: self.build.clone(),
            received_on: self.received_on,
            received_precision: self.received_precision.clone(),
            revision: self.revision.clone(),
            source_ref: self.source_ref.clone(),
        }
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AssetRow {
    pub id: Uuid,
    pub delivery_id: Uuid,
    pub profile_id: Uuid,
    pub role: String,
    pub label: Option<String>,
    pub parent_asset_id: Option<Uuid>,
    pub byte_size: Option<i64>,
    pub sha256: Option<String>,
    pub storage: String,
    pub document_id: Option<Uuid>,
    pub dataset_id: Option<Uuid>,
    pub dataset_file: Option<String>,
    pub storage_id: Option<String>,
    pub location_ref: Option<String>,
    pub pipeline_version: Option<String>,
    pub reference_version: Option<String>,
    pub verification_state: String,
    pub verified_at: Option<DateTime<Utc>>,
    pub status: String,
    pub status_reason: Option<String>,
    pub src_id: String,
    pub recorded_at: DateTime<Utc>,
    /// An integrity check is queued or running.
    pub checking: bool,
}

impl AssetRow {
    /// The root a reference lives under (never its path).
    pub fn root(&self) -> Option<&str> {
        self.location_ref
            .as_deref()
            .and_then(|l| l.split_once(':'))
            .map(|(r, _)| r)
    }

    /// One plain integrity word for people: verified, unchecked, problem or unavailable.
    pub fn integrity(&self) -> &'static str {
        match (self.storage.as_str(), self.verification_state.as_str()) {
            ("unavailable", _) => "unavailable",
            (_, "verified") => "verified",
            (_, "unchecked") => "unchecked",
            _ => "problem",
        }
    }
}

/// A linked dataset as a delivery shows it.
#[derive(Debug, Clone, sqlx::FromRow, Serialize)]
pub struct LinkedDataset {
    #[serde(skip)]
    pub delivery_id: Uuid,
    pub id: Uuid,
    pub assay: String,
    pub build: String,
    pub status: String,
    pub imported_at: DateTime<Utc>,
    pub src_id: String,
}

/// One current delivery with what the caller may see of it.
#[derive(Debug, Clone)]
pub struct Delivery {
    pub row: DeliveryRow,
    pub revisions: i64,
    pub assets: Vec<AssetRow>,
    pub datasets: Vec<LinkedDataset>,
}

impl Delivery {
    /// Visible files by integrity word.
    pub fn integrity(&self) -> BTreeMap<&'static str, i64> {
        let mut out = BTreeMap::from([("verified", 0), ("unchecked", 0), ("problem", 0), ("unavailable", 0)]);
        for a in &self.assets {
            *out.entry(a.integrity()).or_insert(0) += 1;
        }
        out
    }
}

#[derive(Debug, Clone, Default)]
pub struct Catalogue {
    pub deliveries: Vec<Delivery>,
    pub withheld: WithheldCounts,
}

pub const ASSET_COLUMNS: &str = "a.id, a.delivery_id, a.profile_id, a.role, a.label, a.parent_asset_id, a.byte_size, \
     a.sha256, a.storage, a.document_id, a.dataset_id, a.dataset_file, a.storage_id, a.location_ref, \
     a.pipeline_version, a.reference_version, a.verification_state, a.verified_at, a.status, a.status_reason, \
     a.src_id, a.recorded_at, exists (select 1 from job j where j.kind = 'genome.verify_asset' \
     and j.state in ('queued', 'running') and j.dedupe_key = 'genome.verify_asset:' || a.id::text) as checking";

/// The deliveries of a profile (newest first) with their assets (in [`ROLES`] order) and linked
/// datasets, each asset kept or counted by [`asset_withheld`]. Without `cutoff` the current ones; with
/// it, the revision, files and links valid at that time ([`valid_at`]), as the profile stood then.
pub async fn catalogue(
    conn: &mut PgConnection,
    profile_id: Uuid,
    gate: &Gate,
    cutoff: Option<DateTime<Utc>>,
) -> Result<Catalogue> {
    let rows: Vec<DeliveryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select * from genome_delivery d where d.profile_id = $1 and {} order by d.recorded_at desc, d.id",
        valid_at("d", "$2")
    )))
    .bind(profile_id)
    .bind(cutoff)
    .fetch_all(&mut *conn)
    .await?;
    let lineages: Vec<Uuid> = rows.iter().map(|r| r.lineage_id).collect();
    let assets: Vec<AssetRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {ASSET_COLUMNS} from genome_asset a where a.profile_id = $1 and a.delivery_id = any($2) \
         and {} order by array_position($4::text[], a.role), a.recorded_at, a.id",
        valid_at("a", "$3")
    )))
    .bind(profile_id)
    .bind(&lineages)
    .bind(cutoff)
    .bind(&ROLES[..])
    .fetch_all(&mut *conn)
    .await?;
    let links: Vec<LinkedDataset> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select l.delivery_id, d.id, d.assay, d.build, d.status, d.imported_at, d.src_id \
         from genome_delivery_dataset l join genome_dataset d on d.id = l.dataset_id and d.profile_id = l.profile_id \
         where l.profile_id = $1 and l.delivery_id = any($2) and {} and d.status <> 'retracted' \
         and ($3::timestamptz is null or d.imported_at <= $3) order by d.imported_at desc, d.id",
        valid_at("l", "$3")
    )))
    .bind(profile_id)
    .bind(&lineages)
    .bind(cutoff)
    .fetch_all(&mut *conn)
    .await?;
    let revisions: Vec<(Uuid, i64)> = sqlx::query_as(
        "select lineage_id, count(*) from genome_delivery where profile_id = $1 and lineage_id = any($2) \
         and ($3::timestamptz is null or recorded_at <= $3) group by lineage_id",
    )
    .bind(profile_id)
    .bind(&lineages)
    .bind(cutoff)
    .fetch_all(&mut *conn)
    .await?;
    let revisions: HashMap<Uuid, i64> = revisions.into_iter().collect();
    let mut out = Catalogue::default();
    let mut by_lineage: HashMap<Uuid, Vec<AssetRow>> = HashMap::new();
    for a in assets {
        match asset_withheld(&a.role, gate) {
            Some(why) => out.withheld.count(why),
            None => by_lineage.entry(a.delivery_id).or_default().push(a),
        }
    }
    let mut linked: HashMap<Uuid, Vec<LinkedDataset>> = HashMap::new();
    for l in links {
        linked.entry(l.delivery_id).or_default().push(l);
    }
    for row in rows {
        let lineage = row.lineage_id;
        out.deliveries.push(Delivery {
            revisions: revisions.get(&lineage).copied().unwrap_or(1),
            assets: by_lineage.remove(&lineage).unwrap_or_default(),
            datasets: linked.remove(&lineage).unwrap_or_default(),
            row,
        });
    }
    Ok(out)
}

/// The ids of a profile's assets valid at `cutoff` ([`valid_at`]; the current ones without it).
pub async fn asset_ids(conn: &mut PgConnection, profile_id: Uuid, cutoff: Option<DateTime<Utc>>) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select a.id from genome_asset a where a.profile_id = $1 and {}",
        valid_at("a", "$2")
    )))
    .bind(profile_id)
    .bind(cutoff)
    .fetch_all(conn)
    .await?)
}

/// One asset of a profile with its delivery's revision, both valid at `cutoff` ([`valid_at`]; the
/// current ones without it), whatever the gate says (the caller applies [`asset_withheld`]).
pub async fn get_asset(
    conn: &mut PgConnection,
    profile_id: Uuid,
    asset_id: Uuid,
    cutoff: Option<DateTime<Utc>>,
) -> Result<Option<(AssetRow, DeliveryRow)>> {
    let asset: Option<AssetRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {ASSET_COLUMNS} from genome_asset a where a.id = $1 and a.profile_id = $2 and {}",
        valid_at("a", "$3")
    )))
    .bind(asset_id)
    .bind(profile_id)
    .bind(cutoff)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(asset) = asset else { return Ok(None) };
    let delivery: Option<DeliveryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select * from genome_delivery d where d.lineage_id = $1 and d.profile_id = $2 and {}",
        valid_at("d", "$3")
    )))
    .bind(asset.delivery_id)
    .bind(profile_id)
    .bind(cutoff)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(delivery.map(|d| (asset, d)))
}

/// The JSON of one asset for the owner's app: everything but the path under its root.
pub fn asset_json(a: &AssetRow) -> Value {
    json!({
        "id": a.id,
        "role": a.role,
        "label": a.label,
        "parent_id": a.parent_asset_id,
        "byte_size": a.byte_size,
        "sha256": a.sha256,
        "storage": a.storage,
        "root": a.root(),
        "document_id": a.document_id,
        "dataset_id": a.dataset_id,
        "dataset_file": a.dataset_file,
        "pipeline_version": a.pipeline_version,
        "reference_version": a.reference_version,
        "verification_state": a.verification_state,
        "integrity": a.integrity(),
        "verified_at": a.verified_at,
        "checking": a.checking,
        "src": a.src_id,
        "recorded_at": a.recorded_at,
    })
}

/// The JSON of one delivery for the owner's app.
pub fn delivery_json(d: &Delivery) -> Value {
    let r = &d.row;
    json!({
        "id": r.lineage_id,
        "revision_id": r.id,
        "revisions": d.revisions,
        "sample_id": r.sample_id,
        "assay": r.assay,
        "supplier": r.supplier,
        "build": r.build,
        "received_on": received_text(r.received_on, r.received_precision.as_deref()),
        "received_precision": r.received_precision,
        "revision": r.revision,
        "source_ref": r.source_ref,
        "src": r.src_id,
        "recorded_at": r.recorded_at,
        "integrity": d.integrity(),
        "assets": d.assets.iter().map(asset_json).collect::<Vec<_>>(),
        "datasets": d.datasets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(genome: bool, raw: bool, sensitive: bool, minor: bool) -> Gate {
        Gate {
            surface: "agents".into(),
            genome,
            raw,
            sensitive,
            minor,
        }
    }

    #[test]
    fn one_rule_per_role_class() {
        let all = gate(true, true, true, false);
        for role in ROLES {
            assert_eq!(asset_withheld(role, &all), None, "{role}");
        }
        assert_eq!(
            asset_withheld("alignment", &gate(true, false, true, false)),
            Some(AssetWithheld::Raw)
        );
        assert_eq!(
            asset_withheld("gvcf_index", &gate(true, false, true, false)),
            Some(AssetWithheld::Raw)
        );
        assert_eq!(asset_withheld("report", &gate(true, false, true, false)), None);
        assert_eq!(
            asset_withheld("report", &gate(true, true, false, false)),
            Some(AssetWithheld::Sensitive)
        );
        assert_eq!(
            asset_withheld("interpretation", &gate(true, true, true, true)),
            Some(AssetWithheld::Minor)
        );
        assert_eq!(asset_withheld("raw_reads", &gate(true, true, false, true)), None);
        assert_eq!(
            asset_withheld("report", &gate(false, true, true, false)),
            Some(AssetWithheld::Raw)
        );
    }

    #[test]
    fn received_dates_keep_their_precision() -> Result<()> {
        assert_eq!(parse_received("2026-03-14")?.1, "day");
        let (d, p) = parse_received("2026-03")?;
        assert_eq!(
            (received_text(Some(d), Some(p)).as_deref(), p),
            (Some("2026-03"), "month")
        );
        let (d, p) = parse_received("2025")?;
        assert_eq!(received_text(Some(d), Some(p)).as_deref(), Some("2025"));
        for bad in ["2026-13", "26-03-14", "2026/03/14", "", "2026-02-30"] {
            assert!(parse_received(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn paths_stay_under_their_root() {
        for ok in ["alex/wgs/x.bam", "x.cram", "a b/c.vcf.gz"] {
            assert!(check_relative_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "/etc/passwd",
            "../x",
            "a/../../b",
            "a//b",
            "a/./b",
            "a\\b",
            "",
            "a/\u{0}b",
        ] {
            assert!(check_relative_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn storage_ids_are_stable_and_opaque() {
        let id = storage_id("nas", "alex/wgs/x.bam");
        assert_eq!(id, storage_id("nas", "alex/wgs/x.bam"));
        assert_ne!(id, storage_id("nas", "alex/wgs/y.bam"));
        assert_ne!(id, storage_id("cold", "alex/wgs/x.bam"));
        assert!(id.starts_with("gs_") && id.len() == 27 && !id.contains("alex"));
    }

    fn manifest(files: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "schema": MANIFEST_SCHEMA,
            "subject": {"sample_id": "SYN-WGS-01"},
            "delivery": {"supplier": "Northwind Genomics", "assay": "wgs", "build": "GRCh38", "received_on": "2026-03"},
            "files": files,
        }))
        .unwrap_or_default()
    }

    #[test]
    fn manifests_name_the_field_they_break() {
        let sha = "a".repeat(64);
        let ok = manifest(json!([
            {"key": "bam", "role": "alignment", "size": 10, "sha256": sha, "location": {"root": "nas", "path": "x.bam"}},
            {"key": "bai", "role": "alignment_index", "parent": "bam"},
        ]));
        assert!(parse_manifest(&ok).is_ok());
        let cases = [
            (json!([{"key": "x", "role": "bam"}]), "role"),
            (json!([{"key": "x", "role": "report", "sha256": "ABC"}]), "sha256"),
            (
                json!([{"key": "x", "role": "report"}, {"key": "x", "role": "report"}]),
                "twice",
            ),
            (json!([{"key": "x", "role": "report", "parent": "y"}]), "parent"),
            (
                json!([{"key": "x", "role": "report", "parent": "y"}, {"key": "y", "role": "report", "parent": "x"}]),
                "cycle",
            ),
            (
                json!([{"key": "x", "role": "alignment", "size": 1, "sha256": sha, "location": {"root": "nas", "path": "../x"}}]),
                "location.path",
            ),
            (
                json!([{"key": "x", "role": "alignment", "location": {"root": "nas", "path": "x"}}]),
                "size and sha256",
            ),
        ];
        for (files, word) in cases {
            let err = parse_manifest(&manifest(files.clone()))
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(err.contains(word), "{files}: {err}");
        }
        let wrong = serde_json::to_vec(&json!({"schema": "x", "subject": {"sample_id": "s"},
            "delivery": {"supplier": "s", "assay": "wgs", "build": "GRCh38"}}))
        .unwrap_or_default();
        assert!(parse_manifest(&wrong).is_err());
    }
}
