//! Import of a genome-facts.json and its raw files (genomics.md 2, 5; `genome/ingest.py`).
//!
//! The facts file (kilobytes) is parsed into `genome_dataset`, `genome_coverage` and `genome_finding`.
//! The tabix-indexed VCF, gVCF and chip site list stay in the blob store, and the dataset points at
//! them only after their sha256 and their index's sha256 match the facts file. A file that fails any
//! check returns `Error::Invalid` (Python's `GenomeImportError`) and the caller's transaction rolls
//! back: nothing is half-imported.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;

use chrono::{DateTime, Utc};
use ownhealth_core::blobs::{BlobOwner, BlobStore, sha256_hex_to_bytes};
use ownhealth_core::ids::short;
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::lock_set::{RowMode, lock_profiles};
use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};
use ownhealth_core::{Error, Result};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use crate::blocking;
use crate::carrier::{FileFacts, tells_carrier_state};
pub use crate::extents::{Backfill, backfill_record_extents, backfill_record_extents_until};
use crate::schema::{ChipSites, all_facts, chip_site_errors, int_of, validate_facts, variant_extent};
use crate::sensitive::{is_sensitive_gene, norm_chrom, spans_overlapping};
use crate::vcf::{VcfFile, is_breakend_alt};

/// role -> (data column, index column)
pub const RAW_ROLES: [(&str, &str, &str); 3] = [
    ("calls_vcf", "vcf_blob", "tbi_blob"),
    ("gvcf", "gvcf_blob", "gvcf_tbi_blob"),
    ("chip_sites", "sites_blob", "sites_tbi_blob"),
];
pub const FINGERPRINT_MIN_SITES: usize = 20;
pub const FINGERPRINT_MIN_CONCORDANCE: f64 = 0.95;
const UNKNOWN_ORDER: [&str; 3] = ["no_call", "not_covered", "not_on_array"];
const REF_ALLELES: [&str; 3] = ["*1", "*1A", "*1.001"];

/// Python's `GenomeImportError`: the file or its raw files cannot be imported, nothing is written.
fn import_error(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

pub(crate) fn s<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

pub(crate) fn arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn genotype(v: &Value) -> Option<&Map<String, Value>> {
    v.get("genotype").and_then(Value::as_object).filter(|g| !g.is_empty())
}

/// One call_state for a finding: alt if any cited site is alt, else the first unknown state, else ref.
/// A finding with no cited site takes the `value.call_state` its producer wrote (schema rule 1:
/// OwnGenome writes it on every PGx and HLA call, `ref` for `Reference/Reference` or CYP2C19 `*38/*38`).
/// Only a file without it falls back to the diplotype: ref only when both alleles are *1.
pub fn finding_call_state(fact: &Value) -> Option<&'static str> {
    let states: Vec<&str> = arr(fact, "variants")
        .iter()
        .filter_map(|v| genotype(v).and_then(|g| g.get("call_state")).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect();
    if !states.is_empty() {
        if states.contains(&"alt") {
            return Some("alt");
        }
        if let Some(u) = UNKNOWN_ORDER.iter().find(|u| states.contains(u)) {
            return Some(u);
        }
        return Some("ref");
    }
    let stated = fact.get("value").and_then(|v| s(v, "call_state"));
    if let Some(state) = crate::CALL_STATES.iter().find(|c| Some(**c) == stated) {
        return Some(state);
    }
    let diplotype = fact.get("value").and_then(|v| s(v, "diplotype")).map(str::trim);
    if let Some(d) = diplotype.filter(|d| !d.is_empty()) {
        let alleles: Vec<&str> = d.split(['/', '|']).map(str::trim).filter(|a| !a.is_empty()).collect();
        let all_ref = !alleles.is_empty() && alleles.iter().all(|a| REF_ALLELES.contains(a));
        return Some(if all_ref { "ref" } else { "alt" });
    }
    None
}

/// (sensitive, adult_onset, carrier), as `genome_finding` stores them: the one rule every reader of a finding
/// follows. Sensitive covers the producer's `sensitive` and `adult_onset` tags and our own gene list, because
/// the consent switch covers both, and any finding that cites a site in a gene of that list, because its text
/// speaks of every site. Carrier covers every finding that tells a carrier state, whatever its category
/// (`carrier.rs`); `file` is the facts file the finding came in (genomics.md 7).
pub fn sensitivity_flags(fact: &Value, file: &FileFacts<'_>) -> (bool, bool, bool) {
    let (_, adult_onset, _) = label_flags(fact);
    (sensitive_fact(fact), adult_onset, tells_carrier_state(fact, file))
}

/// The first of [`sensitivity_flags`], which the finding alone settles.
pub(crate) fn sensitive_fact(fact: &Value) -> bool {
    label_flags(fact).0 || arr(fact, "variants").iter().any(in_sensitive_gene)
}

/// True when a cited variant overlaps a sensitive gene span, or joins one as a breakend. A variant that cannot
/// be placed counts as inside.
fn in_sensitive_gene(v: &Value) -> bool {
    places(v).is_none_or(|all| {
        all.iter()
            .any(|(c, start, end)| !spans_overlapping(c, *start, *end).is_empty())
    })
}

/// Where a cited variant lies, as (chromosome, first base, last base): its own extent, and the mate of a
/// breakend. None when it cannot be placed: the importer refuses most of these today, but an earlier version may
/// have stored one. That is an unknown chromosome or position, a symbolic allele without a usable end, and a
/// breakend whose mate is missing or unreadable.
pub(crate) fn places(v: &Value) -> Option<Vec<(String, i64, i64)>> {
    let place = |chrom: &str, pos: i64, end: i64| Some((norm_chrom(chrom).filter(|_| pos >= 1)?, pos, end));
    let alt = s(v, "alt").unwrap_or_default();
    let (pos, end) = variant_extent(v);
    if alt.starts_with('<') && int_of(v.get("end")) < pos {
        return None;
    }
    let mut out = vec![place(s(v, "chrom")?, pos, end)?];
    // `G.` and `.G` are breakends that name no mate
    let single = alt.len() > 1 && (alt.starts_with('.') || alt.ends_with('.'));
    if single || is_breakend_alt(alt) {
        let (chrom, pos) = breakend_mate(alt)?;
        out.push(place(chrom, pos, pos)?);
    }
    Some(out)
}

/// The mate a breakend ALT names between its two brackets: `G]chr17:43000000]` gives chr17 and 43000000. None
/// for any other shape.
fn breakend_mate(alt: &str) -> Option<(&str, i64)> {
    let mut parts = alt.split(['[', ']']);
    let (before, mate, after) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || before.is_empty() == after.is_empty() {
        return None;
    }
    let (chrom, pos) = mate.rsplit_once(':')?;
    Some((chrom, pos.parse().ok()?))
}

/// [`sensitivity_flags`] by the finding's own label, category and gene, whatever sites it cites. PRS counts
/// as adult-onset so the minor rule withholds it.
pub(crate) fn label_flags(fact: &Value) -> (bool, bool, bool) {
    let level = fact.get("sensitivity").and_then(|x| s(x, "level")).unwrap_or("normal");
    let category = s(fact, "category").unwrap_or_default();
    let adult_onset = level == "adult_onset" || category == "prs";
    let sensitive = level == "sensitive" || level == "adult_onset" || is_sensitive_gene(s(fact, "gene"));
    (sensitive, adult_onset, category == "carrier")
}

/// Applies [`sensitivity_flags`] to the findings already stored, and to the ClinVar events and open alerts of
/// each finding it raises: a finding stored under an earlier rule or gene list is withheld from the first start
/// on, without a new import. It only raises flags. Returns how many findings it raised.
pub async fn recheck_stored_flags(pool: &sqlx::PgPool) -> Result<usize> {
    let mut tx = pool.begin().await?;
    // before the first migration there is nothing to check
    let on_file: bool = sqlx::query_scalar("select to_regclass('genome_finding') is not null")
        .fetch_one(&mut *tx)
        .await?;
    if !on_file {
        return Ok(0);
    }
    // the persons first, step 1 of the lock order: a deletion of one holds its row, and removes the findings
    // before the review items that `apply_to_stored` changes first
    let persons: Vec<Uuid> = sqlx::query_scalar("select distinct profile_id from genome_dataset")
        .fetch_all(&mut *tx)
        .await?;
    let persons: BTreeMap<Uuid, RowMode> = persons.into_iter().map(|id| (id, RowMode::Share)).collect();
    lock_profiles(&mut tx, &persons, None).await?;
    let raised = apply_to_stored(&mut tx, None, None).await?;
    crate::clinvar::unmarked_events(&mut tx).await?;
    tx.commit().await?;
    Ok(raised)
}

/// One stored finding for [`apply_to_stored`].
#[derive(sqlx::FromRow)]
struct StoredFact {
    id: Uuid,
    dataset_id: Uuid,
    fact_id: String,
    fact: Json<Value>,
    sensitive: bool,
    carrier: bool,
    withdrawn: bool,
}

/// [`recheck_stored_flags`] inside the caller's transaction, for one profile or all. A withdrawal runs it too: a
/// finding that was shown because of a second variant is withheld once that variant is withdrawn. A restore passes
/// the fact id it restored, and undoes that: the carrier flag of each finding of the same file and gene is lowered
/// when the rule no longer holds for it. `carrier` holds the answer of that one rule and nothing else, so lowering
/// it exposes nothing that is withheld for another reason. The sensitive and adult-onset flags are never lowered.
pub(crate) async fn apply_to_stored(
    conn: &mut PgConnection,
    profile_id: Option<Uuid>,
    restored: Option<&str>,
) -> Result<usize> {
    // one process at a time: the app and a worker may start together
    sqlx::query("select pg_advisory_xact_lock(555, 0)")
        .execute(&mut *conn)
        .await?;
    let on_file = crate::withdrawal::on_file(&mut *conn).await?;
    let sql = format!(
        "select f.id, f.dataset_id, f.fact_id, f.fact, f.sensitive, f.carrier, {} as withdrawn from genome_finding f \
         where $1::uuid is null or f.profile_id = $1 order by f.dataset_id, f.id",
        crate::withdrawal::withdrawn_sql("f", "clock_timestamp()", on_file)
    );
    let rows: Vec<StoredFact> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(profile_id)
        .fetch_all(&mut *conn)
        .await?;
    let datasets: Vec<(Uuid, Json<Value>, Json<Value>)> =
        sqlx::query_as("select id, subject, qc from genome_dataset where $1::uuid is null or profile_id = $1")
            .bind(profile_id)
            .fetch_all(&mut *conn)
            .await?;
    let files: HashMap<Uuid, (&Value, &Value)> = datasets.iter().map(|(id, s, q)| (*id, (&s.0, &q.0))).collect();
    let (mut sensitive, mut carrier): (Vec<Uuid>, Vec<Uuid>) = (Vec::new(), Vec::new());
    let mut lowered: Vec<Uuid> = Vec::new();
    let gene_of = |r: &StoredFact| s(&r.fact.0, "gene").unwrap_or_default().trim().to_uppercase();
    for stored in rows.chunk_by(|a, b| a.dataset_id == b.dataset_id) {
        let Some((subject, qc)) = stored.first().and_then(|r| files.get(&r.dataset_id)) else {
            continue;
        };
        let kept = stored.iter().filter(|r| !r.withdrawn).map(|r| &r.fact.0).collect();
        let file = FileFacts::new(subject, qc, kept);
        let gene = stored
            .iter()
            .find(|r| Some(r.fact_id.as_str()) == restored)
            .map(gene_of)
            .filter(|g| !g.is_empty());
        for r in stored {
            let flags = sensitivity_flags(&r.fact.0, &file);
            if r.carrier && !flags.2 && gene.as_ref() == Some(&gene_of(r)) {
                lowered.push(r.id);
            }
            if flags.0 && !r.sensitive {
                sensitive.push(r.id);
            }
            if flags.2 && !r.carrier {
                carrier.push(r.id);
            }
        }
    }
    let raised: Vec<Uuid> = sensitive.iter().chain(&carrier).copied().collect();
    let left = crate::clinvar::left_to_shown(&mut *conn, &raised).await?;
    let mut sensitive_events = events_of(&mut *conn, &sensitive).await?;
    let mut carrier_events = events_of(&mut *conn, &carrier).await?;
    for events in [&mut sensitive_events, &mut carrier_events] {
        events.retain(|e| left.iter().all(|(line, _)| line != e));
    }
    // review items before findings, the order a retraction takes them in: another process may be serving
    crate::clinvar::withhold_alerts(&mut *conn, &sensitive_events, false).await?;
    crate::clinvar::withhold_alerts(&mut *conn, &carrier_events, true).await?;
    for (sql, ids) in [
        (
            "update genome_finding set sensitive = true where id = any($1)",
            &sensitive,
        ),
        ("update genome_finding set carrier = true where id = any($1)", &carrier),
        (
            "update genome_event set sensitive = true where id = any($1) and not sensitive",
            &sensitive_events,
        ),
        (
            "update genome_event set carrier = true where id = any($1) and not carrier",
            &carrier_events,
        ),
        // only an event that names the finding took its flag from it
        (
            "update genome_event e set carrier = false from genome_finding f where f.id = any($1) \
             and f.dataset_id = e.dataset_id and coalesce(e.fact_id, e.old ->> 'fact_id') = f.fact_id",
            &lowered,
        ),
        ("update genome_finding set carrier = false where id = any($1)", &lowered),
    ] {
        if !ids.is_empty() {
            sqlx::query(sql).bind(ids).execute(&mut *conn).await?;
        }
    }
    for (line, now) in left {
        sqlx::query("update genome_event set old = old || $2 where id = $1")
            .bind(line)
            .bind(now)
            .execute(&mut *conn)
            .await?;
    }
    Ok(sensitive.iter().chain(&carrier).collect::<HashSet<_>>().len())
}

/// The ClinVar events that rest on these findings. An event names its finding in `fact_id`, one from before that
/// column in `old`. One that names none is matched by the ClinVar record the finding cites.
async fn events_of(conn: &mut PgConnection, findings: &[Uuid]) -> Result<Vec<Uuid>> {
    if findings.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_scalar(
        "select distinct e.id from genome_event e join genome_finding f on f.dataset_id = e.dataset_id \
         where f.id = any($1) \
         and case when coalesce(e.fact_id, e.old ->> 'fact_id') is null \
         then jsonb_path_exists(f.fact, '$.variants[*] ? (@.clinvar_variation_id == $v)', \
         jsonb_build_object('v', e.variation_id)) \
         else coalesce(e.fact_id, e.old ->> 'fact_id') = f.fact_id end",
    )
    .bind(findings)
    .fetch_all(conn)
    .await?)
}

/// The profile's findings withdrawn now, by fact id.
async fn withdrawn_ids(conn: &mut PgConnection, profile_id: Uuid) -> Result<HashSet<String>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "select fact_id from genome_finding_withdrawal where profile_id = $1 and restored_at is null",
    )
    .bind(profile_id)
    .fetch_all(conn)
    .await?;
    Ok(ids.into_iter().collect())
}

fn rehash(blobs: &BlobStore, owner: BlobOwner, sha: &str) -> Result<String> {
    let mut file = blobs.open_seek(owner, sha)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn fingerprint_concordance(a: &str, b: &str) -> Option<(f64, usize)> {
    let pairs: Vec<(char, char)> = a
        .chars()
        .zip(b.chars())
        .filter(|(x, y)| *x != '.' && *y != '.')
        .collect();
    if pairs.len() < FINGERPRINT_MIN_SITES {
        return None;
    }
    let same = pairs.iter().filter(|(x, y)| x == y).count();
    Some((same as f64 / pairs.len() as f64, pairs.len()))
}

/// Python's `f"{x:.0%}"`.
fn pct(x: f64) -> String {
    format!("{:.0}%", x * 100.0)
}

/// A raw file may be linked when it came with this upload or is already this profile's: the facts
/// file names raw files by sha256, and a hash on its own grants nothing.
async fn owned(conn: &mut PgConnection, profile_id: Uuid, sha: &str, attachments: &[(String, String)]) -> Result<bool> {
    if attachments.iter().any(|(_, a)| a == sha) {
        return Ok(true);
    }
    let found: Option<i32> = sqlx::query_scalar(
        "select 1 from genome_dataset where profile_id = $1 and $2 in \
         (vcf_blob, tbi_blob, gvcf_blob, gvcf_tbi_blob, sites_blob, sites_tbi_blob) limit 1",
    )
    .bind(profile_id)
    .bind(sha256_hex_to_bytes(sha)?)
    .fetch_optional(conn)
    .await?;
    Ok(found.is_some())
}

/// The longest path kept from a facts file, in characters.
const PATH_MAX: usize = 1024;

/// Where the dataset's files live, as the facts file says: `files[]` (role, path relative to the sample
/// folder, size, index path) and the optional `inputs[]` (the reads or VCF the run started from). Paths
/// only, clipped to [`PATH_MAX`]; an entry with no path is left out.
pub fn file_locations(doc: &Value) -> (Vec<Value>, Vec<Value>) {
    let path = |v: &Value, key: &str| {
        s(v, key)
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| p.chars().filter(|c| !c.is_control()).take(PATH_MAX).collect::<String>())
    };
    let bytes = |v: &Value| v.get("bytes").and_then(Value::as_u64);
    let files = arr(doc, "files")
        .iter()
        .filter_map(|f| {
            Some(json!({
                "role": s(f, "role"),
                "path": path(f, "path")?,
                "bytes": bytes(f),
                "index_path": path(f, "index_path"),
            }))
        })
        .collect();
    let inputs = arr(doc, "inputs")
        .iter()
        .filter_map(|i| Some(json!({"kind": s(i, "kind"), "path": path(i, "path")?, "bytes": bytes(i)})))
        .collect();
    (files, inputs)
}

/// Like [`file_locations`], but for legacy duplicate-role facts files backfilled on re-import:
/// when a raw role appears more than once, mark each entry's `attached` from the dataset's exact
/// stored blob sha256 so a missing duplicate entry is not shown as held.
fn file_locations_for_existing(
    doc: &Value,
    vcf: Option<&str>,
    gvcf: Option<&str>,
    sites: Option<&str>,
) -> (Vec<Value>, Vec<Value>) {
    let (mut files, inputs) = file_locations(doc);
    let mut role_counts: HashMap<&str, usize> = HashMap::new();
    let kept: Vec<&Value> = arr(doc, "files")
        .iter()
        .filter(|f| s(f, "path").map(str::trim).is_some_and(|p| !p.is_empty()))
        .collect();
    for f in &kept {
        if let Some(role) = s(f, "role")
            && RAW_ROLES.iter().any(|(r, _, _)| *r == role)
        {
            *role_counts.entry(role).or_insert(0) += 1;
        }
    }
    if role_counts.values().any(|&n| n > 1) {
        for (raw, out) in kept.iter().zip(files.iter_mut()) {
            let role = s(raw, "role").unwrap_or_default();
            if role_counts.get(role).copied().unwrap_or(0) <= 1 {
                continue;
            }
            let stored = match role {
                "calls_vcf" => vcf,
                "gvcf" => gvcf,
                "chip_sites" => sites,
                _ => None,
            };
            let attached = stored.is_some() && s(raw, "sha256") == stored;
            if let Some(o) = out.as_object_mut() {
                o.insert("attached".into(), Value::Bool(attached));
            }
        }
    }
    (files, inputs)
}

/// Column -> blob sha (bytes) for every raw file the facts list, we hold and this profile may use
/// (uploaded with it, or already its own), after a sha256 check; plus the files that are missing.
async fn raw_files(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    doc: &Value,
    attachments: &[(String, String)],
    profile_id: Uuid,
) -> Result<(HashMap<&'static str, Vec<u8>>, Vec<String>)> {
    let files = arr(doc, "files");
    let mut listed: Vec<&str> = Vec::new();
    for f in files {
        listed.extend(s(f, "sha256"));
        listed.extend(s(f, "index_sha256").filter(|i| !i.is_empty()));
    }
    // no message quotes a digest: whoever reads it may not be allowed to open the file (#599)
    for (name, sha) in attachments {
        if !listed.contains(&sha.as_str()) {
            return Err(import_error(format!(
                "{name}: its sha256 matches no file listed in the facts file, so it is not a file this \
                 genome-facts.json describes. Nothing was imported."
            )));
        }
    }
    let mut columns: HashMap<&'static str, Vec<u8>> = HashMap::new();
    let mut missing = Vec::new();
    // Every role is counted before its file is checked: a second file of a role is refused even when
    // the first one is not on hand, so each listed file says for itself whether it is held.
    let mut roles: Vec<&str> = Vec::new();
    for f in files {
        let role = s(f, "role").unwrap_or_default();
        let Some(&(role, data_col, index_col)) = RAW_ROLES.iter().find(|(r, _, _)| *r == role) else {
            continue;
        };
        if roles.contains(&role) {
            return Err(import_error(format!(
                "the facts file lists two {role} files; v1 takes one per role"
            )));
        }
        roles.push(role);
        let (sha, idx) = (
            s(f, "sha256").unwrap_or_default(),
            s(f, "index_sha256").unwrap_or_default(),
        );
        let path = s(f, "path").unwrap_or_default();
        let mut usable = true;
        for h in [sha, idx] {
            if !(blobs.exists(BlobOwner::Profile(profile_id), h)
                && owned(&mut *conn, profile_id, h, attachments).await?)
            {
                usable = false;
                break;
            }
        }
        if !usable {
            missing.push(format!("{role} {path}"));
            continue;
        }
        let index_label = s(f, "index_path").filter(|p| !p.is_empty()).unwrap_or("index");
        let (store, files) = (
            blobs.clone(),
            [
                (sha.to_string(), path.to_string()),
                (idx.to_string(), index_label.to_string()),
            ],
        );
        blocking(move || check_raw_file(&store, BlobOwner::Profile(profile_id), role, &files)).await?;
        columns.insert(data_col, sha256_hex_to_bytes(sha)?);
        columns.insert(index_col, sha256_hex_to_bytes(idx)?);
    }
    Ok((columns, missing))
}

/// The stored bytes of a raw file and its index match their sha256, and they open as a bgzipped VCF
/// with a tabix index. `files` is [(data sha, path), (index sha, index path)].
fn check_raw_file(
    blobs: &BlobStore,
    owner: BlobOwner,
    role: &'static str,
    files: &[(String, String); 2],
) -> Result<()> {
    for (want, label) in files {
        // a store that seals refuses a changed file when it opens it: the same answer as a mismatch
        let got = match rehash(blobs, owner, want) {
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData => None,
            r => Some(r?),
        };
        if got.as_deref() != Some(want.as_str()) {
            return Err(import_error(format!(
                "{label}: stored bytes do not match the sha256 in the facts file"
            )));
        }
    }
    let [(sha, path), (idx, _)] = files;
    let (data, index) = (blobs.open_seek(owner, sha)?, blobs.open_seek(owner, idx)?);
    let invalid_vcf = |e| import_error(format!("{path}: not a bgzipped VCF with a tabix index ({e})"));
    let mut vf = VcfFile::from_readers(data, index).map_err(invalid_vcf)?;
    vf.check_header().map_err(invalid_vcf)?;
    vf.check_chromosomes().map_err(import_error)?;
    // calls_vcf and gvcf are scanned in store_extents; chip_sites has no extent scan, so check it here.
    if role == "chip_sites" {
        crate::extents::check_plain_vcf(blobs, owner, sha, "chip_sites").map_err(|e| match e {
            Error::Io(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                import_error(format!("a raw genome file could not be read to the end ({e})"))
            }
            e => e,
        })?;
    }
    Ok(())
}

/// Rule 7's site-list check, with the chip_sites file opened when it is on hand.
fn chip_errors(blobs: &BlobStore, owner: BlobOwner, doc: &Value, has_sites: bool) -> Result<Vec<String>> {
    let file = arr(doc, "files").iter().find(|f| s(f, "role") == Some("chip_sites"));
    let (Some(f), true) = (file, has_sites) else {
        return Ok(chip_site_errors(doc, None));
    };
    let data = blobs.open_seek(owner, s(f, "sha256").unwrap_or_default())?;
    let index = blobs.open_seek(owner, s(f, "index_sha256").unwrap_or_default())?;
    let vf = VcfFile::from_readers(data, index)?;
    let vf = RefCell::new(vf);
    // Under every name the index has for the chromosome (`chr7`, `7`, `07`), as the lookups read it.
    let probed = |chrom: &str, pos: i64| -> bool {
        vf.try_borrow_mut().is_ok_and(|mut vf| {
            vf.fetch_chrom(chrom, pos, pos)
                .is_ok_and(|records| records.iter().any(|r| !r.unreadable && r.pos == pos))
        })
    };
    Ok(chip_site_errors(doc, Some(&probed)))
}

/// The source id of a finding. The random end is always there, so the form of an id never depends on what is
/// already stored (#577).
fn finding_src_id(fact_id: &str) -> String {
    format!("src_g_{}_{}", fact_id.get(2..12).unwrap_or_default(), short(8))
}

/// The kind of the job that reads a genome-facts file.
pub const JOB: &str = "import.genome_facts";
/// What joins the file name and the first problem in the error of a file that breaks the import rules.
const INVALID_FILE: &str = " is not a valid genome-facts file:\n- ";
/// What a minor's failed import says in place of every problem with a single fact.
pub const MINOR_FACT_PROBLEM: &str = "Some facts in the file break the import rules. The details are not shown for a \
                                      minor, because they can name a hidden result. Check the file in OwnGenome, \
                                      which made it.";

fn invalid(filename: &str, errors: &[String]) -> Error {
    import_error(format!("{filename}{INVALID_FILE}{}", errors.join("\n- ")))
}

/// The words before a digest in the two errors that quoted one.
const QUOTED_A_DIGEST: [&str; 2] = [": its sha256 (", ": stored bytes do not match sha256 "];

/// The stored error of a failed import without the start of a digest, which an older version quoted: 12 digits
/// and `…` (#599). A stored error keeps its first 500 characters, so a long file name can cut it inside the digits.
pub fn error_without_digest(text: &str) -> String {
    let parts: Vec<&str> = text.split('…').collect();
    let (last, quoted) = parts.split_last().unwrap_or((&text, &[]));
    let mut out = String::new();
    for part in quoted {
        let start = part.len().checked_sub(12).filter(|at| {
            let digits = part.get(*at..);
            digits.is_some_and(|digits| digits.chars().all(|c| c.is_ascii_hexdigit()))
        });
        out.push_str(&part[..start.unwrap_or(part.len())]);
        out.push('…');
    }
    let cut = QUOTED_A_DIGEST.iter().find_map(|quote| {
        let at = last.rfind(quote)? + quote.len();
        let digits = &last[at..];
        (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit())).then_some(at)
    });
    match cut {
        Some(at) => {
            out.push_str(&last[..at]);
            out.push('…');
        }
        None => out.push_str(last),
    }
    out
}

/// The stored error of a failed import as a reader of a minor's data may have it (#561). A problem with a
/// single fact names its place, category or position, so it could name a result the minor rule keeps back.
/// From the first such line on, one fixed sentence stands for the rest, whichever fact it is and however many
/// there are. A problem with the file itself stays when it comes first. The stored text can be cut short.
pub fn error_for_a_minor(text: &str) -> String {
    let Some((name, problems)) = text.split_once(INVALID_FILE) else {
        return text.to_string();
    };
    let about_the_file = |line: &&str| {
        let of_a_fact = ["$.facts", "$.structural_facts"]
            .iter()
            .any(|path| line.starts_with(path) || path.starts_with(line));
        let of_the_file = line.starts_with("$.")
            || (line.starts_with("$: ") && line.ends_with(" is a required property"))
            || line.starts_with("unsupported genome-facts version ")
            || line.starts_with("not a genome-facts document: ");
        of_the_file && !of_a_fact
    };
    let lines: Vec<&str> = problems.split("\n- ").collect();
    let mut shown: Vec<&str> = lines.iter().copied().take_while(about_the_file).collect();
    if shown.len() == lines.len() {
        return text.to_string();
    }
    shown.push(MINOR_FACT_PROBLEM);
    format!("{name}{INVALID_FILE}{}", shown.join("\n- "))
}

/// Python `a or b` over two JSON values.
fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    a.filter(|v| crate::findings::truthy(v)).or(b)
}

/// A JSON number as Python handed it to psycopg: integers exactly, floats as float8.
fn number_parts(v: Option<&Value>) -> (Option<i64>, Option<f64>) {
    match v {
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => (Some(i), None),
            None => (None, n.as_f64()),
        },
        _ => (None, None),
    }
}

/// Import the genome-facts.json stored as `document_id` (its profile must be set).
///
/// `attachments` maps uploaded file names to their blob sha256 (the .vcf.gz and .tbi uploaded with it).
/// Raw files already linked to this profile under the sha256 the facts file names are used too.
/// Re-importing the same bytes is a no-op; a new file for the same sample supersedes the old one.
/// `imported_at` backdates the import (demo seed); default now.
pub async fn import(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    attachments: &[(String, String)],
    actor_user: Option<Uuid>,
    imported_at: Option<DateTime<Utc>>,
) -> Result<ImportSummary> {
    let row: Option<(Uuid, Option<Uuid>, String, Option<String>)> = sqlx::query_as(
        "select household_id, profile_id, encode(blob_sha256, 'hex') as sha, filename from document where id = $1",
    )
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((household_id, profile_id, sha, filename)) = row else {
        return Err(import_error(format!("document {document_id} not found")));
    };
    let Some(profile_id) = profile_id else {
        return Err(import_error("assign the genome-facts file to a profile first"));
    };
    let filename = filename
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| "genome-facts.json".into());
    let bytes = blobs.get_bytes(BlobOwner::Profile(profile_id), &sha)?;
    let doc: Value = match std::str::from_utf8(&bytes)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(t).map_err(|e| e.to_string()))
    {
        Ok(doc) => doc,
        Err(e) => return Err(import_error(format!("{filename}: not valid JSON ({e})"))),
    };
    let errors = validate_facts(&doc, ChipSites::Defer);
    if !errors.is_empty() {
        return Err(invalid(&filename, &errors));
    }
    let facts: Vec<&Value> = all_facts(&doc).map(|(_, fact, _)| fact).collect();
    let mut summary = ImportSummary::new(document_id.to_string());
    let sha_bytes = sha256_hex_to_bytes(&sha)?;
    type SameDataset = (
        Uuid,
        Uuid,
        String,
        Option<Uuid>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let same: Option<SameDataset> = sqlx::query_as(
        "select profile_id, id, status, document_id, encode(vcf_blob, 'hex'), \
         encode(gvcf_blob, 'hex'), encode(sites_blob, 'hex') from genome_dataset where facts_sha256 = $1",
    )
    .bind(&sha_bytes)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((owner, dataset_id, status, first_document, vcf_hex, gvcf_hex, sites_hex)) = same {
        if owner != profile_id {
            return Err(import_error(format!(
                "{filename}: this exact file is already imported for another profile"
            )));
        }
        // A dataset imported before its file list was kept (migration 0303) gets it now, whether or not
        // anything else of the file is still unread.
        let (files, inputs) =
            file_locations_for_existing(&doc, vcf_hex.as_deref(), gvcf_hex.as_deref(), sites_hex.as_deref());
        sqlx::query(
            "update genome_dataset set files = $2, inputs = $3 where id = $1 \
             and (files, inputs) is distinct from ($2, $3)",
        )
        .bind(dataset_id)
        .bind(Json(&files))
        .bind(Json(&inputs))
        .execute(&mut *conn)
        .await?;
        // A reader that predates `structural_facts` skips that key yet records the whole file's hash. Its
        // structural findings were then never read: read them now into the same dataset, so the file is not
        // taken as fully imported while part of it was not. A superseded dataset stays as it was.
        let have: HashSet<String> = sqlx::query_scalar("select fact_id from genome_finding where dataset_id = $1")
            .bind(dataset_id)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
        let unread: Vec<&Value> = all_facts(&doc)
            .filter(|(_, fact, structural)| *structural && !have.contains(&crate::schema::stored_id(fact)))
            .map(|(_, fact, _)| fact)
            .collect();
        if status != "current" || unread.is_empty() {
            summary.skipped = facts.len() as i64;
            summary.reasons.insert("duplicate_facts_file".into(), 1);
            return Ok(summary);
        }
        let producer = doc.get("provenance").cloned().unwrap_or_else(|| json!({}));
        let withdrawn = withdrawn_ids(&mut *conn, profile_id).await?;
        let file = file_facts(&doc, &withdrawn);
        let to = FactTarget {
            dataset_id,
            profile_id,
            document_id: first_document.unwrap_or(document_id),
            filename: &filename,
            producer: &producer,
            file: &file,
            actor_user,
            imported_at,
        };
        let raised = insert_facts(&mut *conn, &to, &unread, &HashMap::new()).await?;
        summary.accepted = unread.len() as i64;
        summary.skipped = (facts.len() - unread.len()) as i64;
        summary
            .reasons
            .insert("structural_facts_read_late".into(), unread.len() as i64);
        if raised > 0 {
            summary.reasons.insert("sensitivity_raised_by_gene_list".into(), raised);
        }
        return Ok(summary);
    }

    let subject = doc.get("subject").cloned().unwrap_or_else(|| json!({}));
    let sample_id = s(&subject, "sample_id").unwrap_or_default().to_string();
    let elsewhere: Option<String> = sqlx::query_scalar(
        "select p.slug from genome_dataset d join profile p on p.id = d.profile_id where d.sample_id = $1 \
         and d.profile_id <> $2 and d.status = 'current' and p.household_id = $3",
    )
    .bind(&sample_id)
    .bind(profile_id)
    .bind(household_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(slug) = elsewhere.filter(|s| !s.is_empty()) {
        return Err(import_error(format!(
            "sample {sample_id} is already imported for profile '{slug}'; nothing was imported"
        )));
    }

    let fingerprint = subject.get("fingerprint").cloned().unwrap_or(Value::Null);
    if let Some(fp) = s(&fingerprint, "genotypes").filter(|f| !f.is_empty()) {
        let others: Vec<(String, Option<String>)> = sqlx::query_as(
            "select sample_id, subject->'fingerprint'->>'genotypes' as g from genome_dataset where profile_id = $1 \
             and status = 'current' and subject->'fingerprint'->>'panel' = $2",
        )
        .bind(profile_id)
        .bind(s(&fingerprint, "panel"))
        .fetch_all(&mut *conn)
        .await?;
        for (other, g) in others {
            if let Some((share, n)) = fingerprint_concordance(fp, g.as_deref().unwrap_or_default())
                && share < FINGERPRINT_MIN_CONCORDANCE
            {
                return Err(import_error(format!(
                    "fingerprint mismatch: this file agrees with source {other} at {} of {n} sites (at least {} \
                     expected for one person). It looks like a different person or a sample swap; nothing was \
                     imported.",
                    pct(share),
                    pct(FINGERPRINT_MIN_CONCORDANCE)
                )));
            }
        }
    }

    let (raw, missing) = raw_files(&mut *conn, blobs, &doc, attachments, profile_id).await?;
    if !missing.is_empty() {
        summary.reasons.insert("raw_file_missing".into(), missing.len() as i64);
    }
    let errors = {
        let (store, doc, has_sites) = (blobs.clone(), doc.clone(), raw.contains_key("sites_blob"));
        blocking(move || chip_errors(&store, BlobOwner::Profile(profile_id), &doc, has_sites)).await?
    };
    if !errors.is_empty() {
        return Err(invalid(&filename, &errors));
    }

    let prov = doc.get("provenance").cloned().unwrap_or_else(|| json!({}));
    let assay = doc.get("assay").cloned().unwrap_or_else(|| json!({}));
    let assay_type = s(&assay, "type").unwrap_or_default();
    let old: Vec<Uuid> = sqlx::query_scalar(
        "select id from genome_dataset where profile_id = $1 and sample_id = $2 and status = 'current'",
    )
    .bind(profile_id)
    .bind(&sample_id)
    .fetch_all(&mut *conn)
    .await?;
    for old_id in &old {
        sqlx::query(
            "update genome_dataset set status = 'superseded', status_reason = 'a newer facts file for this sample', \
             superseded_at = now() where id = $1",
        )
        .bind(old_id)
        .execute(&mut *conn)
        .await?;
    }
    let mut previous: HashMap<String, Uuid> = HashMap::new();
    if !old.is_empty() {
        let rows: Vec<(Uuid, String)> =
            sqlx::query_as("select id, fact_id from genome_finding where dataset_id = any($1) and status = 'current'")
                .bind(&old)
                .fetch_all(&mut *conn)
                .await?;
        for (id, fid) in rows {
            previous.insert(fid, id);
        }
        sqlx::query(
            "update genome_finding set status = 'superseded', status_reason = 're-run', superseded_at = now() \
             where dataset_id = any($1) and status = 'current'",
        )
        .bind(&old)
        .execute(&mut *conn)
        .await?;
    }

    let pipeline = s(&prov, "pipeline").unwrap_or_default();
    let version = s(&prov, "version").unwrap_or_default();
    let generated: String = s(&prov, "generated_utc").unwrap_or_default().chars().take(10).collect();
    let actor_kind = if actor_user.is_some() { "user" } else { "system" };
    let new_src = |import_ref: String, label: String, id: String| SrcIn {
        profile_id: Some(profile_id),
        document_id: Some(document_id),
        import_ref: Some(import_ref),
        label: Some(label),
        actor_kind: actor_kind.into(),
        actor_id: actor_user,
        id: Some(id),
        ..SrcIn::new("genome_facts")
    };
    let dataset_src = ensure_src(
        &mut *conn,
        &SrcRef::New(new_src(
            filename.clone(),
            format!("{pipeline} {version} · {assay_type} · {generated}"),
            format!("src_gd_{}", short(8)),
        )),
        None,
    )
    .await?;
    let db_versions = prov.get("db_versions").cloned().unwrap_or_else(|| json!({}));
    let producer: Map<String, Value> = prov
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(k, _)| *k != "db_versions")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    let qc = doc
        .get("qc")
        .filter(|q| crate::findings::truthy(q))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let col = |c: &str| raw.get(c).cloned();
    let (files, inputs) = file_locations(&doc);
    let dataset_id: Uuid = sqlx::query_scalar(
        "insert into genome_dataset (profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob, \
         vcf_blob, tbi_blob, gvcf_blob, gvcf_tbi_blob, sites_blob, sites_tbi_blob, build, owngenome_version, \
         db_versions, src_id, document_id, assay_detail, producer, subject, qc, imported_at, files, inputs) \
         values ($1, $2, $3, $4, $5, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, \
         coalesce(cast($21 as timestamptz), now()), $22, $23) returning id",
    )
    .bind(profile_id)
    .bind(&sample_id)
    .bind(assay_type)
    .bind(s(&doc, "schema"))
    .bind(&sha_bytes)
    .bind(col("vcf_blob"))
    .bind(col("tbi_blob"))
    .bind(col("gvcf_blob"))
    .bind(col("gvcf_tbi_blob"))
    .bind(col("sites_blob"))
    .bind(col("sites_tbi_blob"))
    .bind(s(&assay, "build"))
    .bind(format!("{pipeline} {version}"))
    .bind(Json(&db_versions))
    .bind(&dataset_src)
    .bind(document_id)
    .bind(Json(&assay))
    .bind(Json(&producer))
    .bind(Json(&subject))
    .bind(Json(&qc))
    .bind(imported_at)
    .bind(Json(&files))
    .bind(Json(&inputs))
    .fetch_one(&mut *conn)
    .await?;

    // Where the long records of the calls VCF and the gVCF reach, for the lookups (#467). A file that does
    // not read to its end as a VCF matching its sha256 refuses the import.
    let hex_of = |c: &str| raw.get(c).map(hex::encode);
    crate::extents::store_extents(
        &mut *conn,
        blobs,
        BlobOwner::Profile(profile_id),
        dataset_id,
        hex_of("vcf_blob"),
        hex_of("gvcf_blob"),
        true,
    )
    .await
    .map_err(|e| match e {
        Error::Io(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            import_error(format!("a raw genome file could not be read to the end ({e})"))
        }
        e => e,
    })?;
    sqlx::query(crate::extents::MARK_SCANNED)
        .bind(dataset_id)
        .bind(crate::extents::SCAN_VERSION)
        .execute(&mut *conn)
        .await?;

    for c in arr(&doc, "coverage") {
        sqlx::query(
            "insert into genome_coverage (dataset_id, scope, target, panel, state, reason, fraction_callable, note) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) on conflict (dataset_id, scope, target) do nothing",
        )
        .bind(dataset_id)
        .bind(s(c, "scope"))
        .bind(s(c, "id"))
        .bind(s(c, "panel"))
        .bind(s(c, "state"))
        .bind(s(c, "reason"))
        .bind(c.get("fraction_callable").and_then(Value::as_f64))
        .bind(s(c, "note"))
        .execute(&mut *conn)
        .await?;
    }

    let withdrawn = withdrawn_ids(&mut *conn, profile_id).await?;
    let file = file_facts(&doc, &withdrawn);
    let to = FactTarget {
        dataset_id,
        profile_id,
        document_id,
        filename: &filename,
        producer: &prov,
        file: &file,
        actor_user,
        imported_at,
    };
    let raised = insert_facts(&mut *conn, &to, &facts, &previous).await?;
    summary.accepted = facts.len() as i64;
    if raised > 0 {
        summary.reasons.insert("sensitivity_raised_by_gene_list".into(), raised);
    }
    Ok(summary)
}

/// What the file says beside each of its findings, without those the person withdrew.
fn file_facts<'a>(doc: &'a Value, withdrawn: &HashSet<String>) -> FileFacts<'a> {
    let facts = all_facts(doc)
        .map(|(_, fact, _)| fact)
        .filter(|f| !withdrawn.contains(&crate::schema::stored_id(f)))
        .collect();
    FileFacts::new(&doc["subject"], &doc["qc"], facts)
}

/// Where [`insert_facts`] writes: the dataset, its profile and document, and the provenance its finding
/// sources are labelled with.
struct FactTarget<'a> {
    dataset_id: Uuid,
    profile_id: Uuid,
    document_id: Uuid,
    filename: &'a str,
    producer: &'a Value,
    file: &'a FileFacts<'a>,
    actor_user: Option<Uuid>,
    imported_at: Option<DateTime<Utc>>,
}

impl FactTarget<'_> {
    fn src(&self, import_ref: String, label: String, id: String) -> SrcIn {
        SrcIn {
            profile_id: Some(self.profile_id),
            document_id: Some(self.document_id),
            import_ref: Some(import_ref),
            label: Some(label),
            actor_kind: if self.actor_user.is_some() { "user" } else { "system" }.into(),
            actor_id: self.actor_user,
            id: Some(id),
            ..SrcIn::new("genome_facts")
        }
    }
}

/// One `genome_finding` row per fact, each with its own source. `previous` maps a fact id to the row it
/// supersedes. Returns how many facts the gene list raised to sensitive, by their gene or a site they cite.
async fn insert_facts(
    conn: &mut PgConnection,
    to: &FactTarget<'_>,
    facts: &[&Value],
    previous: &HashMap<String, Uuid>,
) -> Result<i64> {
    let pipeline = s(to.producer, "pipeline").unwrap_or_default();
    let version = s(to.producer, "version").unwrap_or_default();
    let mut raised = 0;
    let empty = json!({});
    for &fact in facts {
        let (sensitive, adult_onset, carrier) = sensitivity_flags(fact, to.file);
        let level = fact.get("sensitivity").and_then(|x| s(x, "level")).unwrap_or("normal");
        if sensitive && level == "normal" {
            raised += 1;
        }
        let first = arr(fact, "variants").first().unwrap_or(&empty);
        let value = fact
            .get("value")
            .filter(|v| crate::findings::truthy(v))
            .unwrap_or(&empty);
        let score = value.get("activity_score").filter(|v| v.is_number());
        let (score_int, score_float) = number_parts(score);
        let fid = crate::schema::stored_id(fact);
        let fid = fid.as_str();
        let gene = s(fact, "gene");
        let category = s(fact, "category").unwrap_or_default();
        let src_id = finding_src_id(fid);
        let src = ensure_src(
            &mut *conn,
            &SrcRef::New(to.src(
                format!("{}#{}", to.filename, s(fact, "id").unwrap_or_default()),
                format!(
                    "{pipeline} {version} · {}",
                    gene.filter(|g| !g.is_empty()).unwrap_or(category)
                ),
                src_id,
            )),
            None,
        )
        .await?;
        sqlx::query(
            "insert into genome_finding (dataset_id, profile_id, fact_id, category, gene, rsid, hgvs, vrs_id, \
             clinvar_variation_id, diplotype, phenotype, activity_score, zygosity, evidence, confidence, \
             call_state, sensitive, adult_onset, carrier, src_id, supersedes, fact, recorded_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, coalesce(cast($12 as numeric), \
             cast(cast($13 as float8) as numeric)), $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, \
             coalesce(cast($24 as timestamptz), now()))",
        )
        .bind(to.dataset_id)
        .bind(to.profile_id)
        .bind(fid)
        .bind(category)
        .bind(gene)
        .bind(s(first, "rsid"))
        .bind(or(first.get("hgvs_c"), first.get("hgvs_p")).and_then(Value::as_str))
        .bind(s(first, "vrs_id"))
        .bind(first.get("clinvar_variation_id").and_then(Value::as_i64))
        .bind(or(value.get("diplotype"), value.get("haplotype")).and_then(Value::as_str))
        .bind(s(value, "phenotype"))
        .bind(score_int)
        .bind(score_float)
        .bind(genotype(first).and_then(|g| g.get("zygosity")).and_then(Value::as_str))
        .bind(fact.get("evidence").and_then(|e| s(e, "level")))
        .bind(fact.get("confidence").and_then(|c| s(c, "level")))
        .bind(finding_call_state(fact))
        .bind(sensitive)
        .bind(adult_onset)
        .bind(carrier)
        .bind(&src)
        .bind(previous.get(fid))
        .bind(Json(fact))
        .bind(to.imported_at)
        .execute(&mut *conn)
        .await?;
    }
    Ok(raised)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_state_of_a_finding() {
        let alt = json!({"variants": [{"genotype": {"call_state": "ref"}}, {"genotype": {"call_state": "alt"}}]});
        assert_eq!(finding_call_state(&alt), Some("alt"));
        let unknown = json!({"variants": [{"genotype": {"call_state": "not_on_array"}}, {"genotype": {"call_state": "no_call"}}]});
        assert_eq!(finding_call_state(&unknown), Some("no_call"));
        assert_eq!(
            finding_call_state(&json!({"value": {"diplotype": "*1/*1"}})),
            Some("ref")
        );
        assert_eq!(
            finding_call_state(&json!({"value": {"diplotype": "*1/*41"}})),
            Some("alt")
        );
        assert_eq!(finding_call_state(&json!({"value": {}})), None);
    }

    #[test]
    fn a_call_with_no_cited_site_takes_the_stated_call_state() {
        // OwnGenome's PGx calls: no sites, the producer's own call state.
        for (diplotype, state) in [
            ("Reference/Reference", "ref"),
            ("*38/*38", "ref"),
            ("*1/Unknown", "no_call"),
            ("*4/*4", "alt"),
        ] {
            let fact = json!({"value": {"diplotype": diplotype, "call_state": state}});
            assert_eq!(finding_call_state(&fact), Some(state), "{diplotype}");
        }
        // An HLA marker carries no diplotype at all.
        let hla = json!({"value": {"marker": "HLA-B*58:01", "present": false, "call_state": "ref"}});
        assert_eq!(finding_call_state(&hla), Some("ref"));
        // Cited sites still decide when there are any.
        let cited = json!({"variants": [{"genotype": {"call_state": "alt"}}], "value": {"call_state": "ref"}});
        assert_eq!(finding_call_state(&cited), Some("alt"));
        // A word outside the five states is not a call state: the diplotype rule decides.
        let odd = json!({"value": {"diplotype": "*1/*1", "call_state": "reference"}});
        assert_eq!(finding_call_state(&odd), Some("ref"));
    }

    #[test]
    fn fingerprint_share() {
        let a = "0".repeat(37);
        assert_eq!(fingerprint_concordance(&a, &a), Some((1.0, 37)));
        assert_eq!(fingerprint_concordance(&a, "0000"), None);
        assert_eq!(pct(0.5135), "51%");
        assert_eq!(pct(0.95), "95%");
    }

    #[test]
    fn file_locations_keep_paths_only() {
        let doc = json!({
            "files": [
                {"role": "calls_vcf", "path": "vcf/sample.vcf.gz", "sha256": "0".repeat(64),
                 "index_path": "vcf/sample.vcf.gz.tbi", "bytes": 1200},
                {"role": "original", "path": "  ", "sha256": "1".repeat(64)},
                {"role": "gvcf", "path": "gvcf/a\u{7}b.g.vcf.gz", "sha256": "2".repeat(64)}
            ],
            "inputs": [
                {"kind": "cram", "path": "/data/sample/sample.cram", "bytes": 9},
                {"kind": "fastq"}
            ]
        });
        let (files, inputs) = file_locations(&doc);
        assert_eq!(files.len(), 2, "a file with no path is left out");
        assert_eq!(files[0]["path"], "vcf/sample.vcf.gz");
        assert_eq!(files[0]["index_path"], "vcf/sample.vcf.gz.tbi");
        assert_eq!(files[0]["bytes"], 1200);
        assert!(files[0].get("sha256").is_none(), "paths only");
        assert_eq!(files[1]["path"], "gvcf/ab.g.vcf.gz", "control characters dropped");
        assert_eq!(files[1]["index_path"], Value::Null);
        assert_eq!(
            inputs,
            vec![json!({"kind": "cram", "path": "/data/sample/sample.cram", "bytes": 9})]
        );
        let long = json!({"inputs": [{"kind": "bam", "path": "x".repeat(PATH_MAX + 50)}]});
        assert_eq!(
            file_locations(&long).1[0]["path"].as_str().map(str::len),
            Some(PATH_MAX)
        );
        assert_eq!(file_locations(&json!({})), (vec![], vec![]));
    }

    #[test]
    fn duplicate_legacy_role_marks_only_the_stored_file_attached() {
        let missing_sha = "a".repeat(64);
        let held_sha = "b".repeat(64);
        let doc = json!({
            "files": [
                {"role": "calls_vcf", "path": "vcf/missing.vcf.gz", "sha256": missing_sha},
                {"role": "calls_vcf", "path": "vcf/held.vcf.gz", "sha256": held_sha}
            ]
        });
        let (files, _) = file_locations_for_existing(&doc, Some(&held_sha), None, None);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "vcf/missing.vcf.gz");
        assert_eq!(files[0]["attached"], false);
        assert_eq!(files[1]["path"], "vcf/held.vcf.gz");
        assert_eq!(files[1]["attached"], true);
        assert!(files[0].get("sha256").is_none());
        assert!(files[1].get("sha256").is_none());
    }

    /// Any cited site in a sensitive gene makes a finding sensitive: by the bases it covers, and by the mate a
    /// breakend names. The site next to it, or a flank, does not.
    #[test]
    fn a_cited_site_in_a_sensitive_gene_makes_a_finding_sensitive() {
        let flag = |v: Value| {
            let open = json!({"chrom": "chr10", "pos": 94_781_859, "ref": "G", "alt": "A"});
            sensitive_fact(&json!({"category": "pgx", "gene": "CYP2C19", "variants": [open, v]}))
        };
        let Some(span) = spans_overlapping("chr19", 44_908_684, 44_908_684).first().copied() else {
            panic!("the APOE span");
        };
        for (inside, v) in [
            (
                true,
                json!({"chrom": "chr19", "pos": 44_908_684, "ref": "T", "alt": "C"}),
            ),
            (true, json!({"chrom": "19", "pos": span.end, "ref": "T", "alt": "C"})),
            (
                false,
                json!({"chrom": "chr19", "pos": span.end + 1, "ref": "T", "alt": "C"}),
            ),
            (
                false,
                json!({"chrom": "chr19", "pos": span.start - 1, "ref": "T", "alt": "C"}),
            ),
            // the second deleted base is the first of the span
            (
                true,
                json!({"chrom": "chr19", "pos": span.start - 1, "ref": "TG", "alt": "T"}),
            ),
            (
                true,
                json!({"chrom": "chr19", "pos": span.start - 9, "end": span.start, "ref": "T", "alt": "<DEL>"}),
            ),
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "ref": "G", "alt": "G]chr19:44908684]"}),
            ),
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "ref": "G", "alt": "[19:44908684[G"}),
            ),
            (
                false,
                json!({"chrom": "chr2", "pos": 1_000_000, "ref": "G", "alt": "G]chr2:2000000]"}),
            ),
            (
                false,
                json!({"chrom": "chr2", "pos": 1_000_000, "end": 1_000_500, "ref": "G", "alt": "<DEL>"}),
            ),
            // none of these can be placed, so none can be shown to be outside
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "end": null, "ref": "G", "alt": "<DEL>"}),
            ),
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "end": 999_999, "ref": "G", "alt": "<DEL>"}),
            ),
            (true, json!({"chrom": "chr19", "pos": 0, "ref": "G", "alt": "A"})),
            (true, json!({"chrom": "chr19", "ref": "G", "alt": "A"})),
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "ref": "G", "alt": "<DEL>"}),
            ),
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "ref": "G", "alt": "G."}),
            ),
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "ref": "G", "alt": ".G"}),
            ),
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "ref": "G", "alt": "G]chr2:0]"}),
            ),
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "ref": "G", "alt": "G]chr2:2000000"}),
            ),
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "ref": "G", "alt": "G]chr2:2000000],G]chr19:44908684]"}),
            ),
            (
                true,
                json!({"chrom": "chr2", "pos": 1_000_000, "ref": "G", "alt": "G]somewhere]"}),
            ),
            (
                true,
                json!({"chrom": "chrUn_1", "pos": 1_000_000, "ref": "G", "alt": "A"}),
            ),
        ] {
            assert_eq!(flag(v.clone()), inside, "{v}");
        }
        let normal = json!({"category": "pgx", "gene": "CYP2C19", "variants": []});
        let alone = FileFacts::new(&json!({}), &json!({}), vec![&normal]);
        assert_eq!(sensitivity_flags(&normal, &alone), (false, false, false));
    }

    #[test]
    fn a_stored_import_error_shows_no_digest() {
        for (stored, shown) in [
            (
                "ValueError: a.vcf.gz: its sha256 (0123456789ab…) matches no file",
                "ValueError: a.vcf.gz: its sha256 (…) matches no file",
            ),
            (
                "ValueError: é….vcf: stored bytes do not match sha256 0123456789ab…",
                "ValueError: é….vcf: stored bytes do not match sha256 …",
            ),
            ("a much longer name…", "a much longer name…"),
            ("no digest 0123456789ab", "no digest 0123456789ab"),
            ("", ""),
        ] {
            assert_eq!(error_without_digest(stored), shown);
        }
        // a file name long enough that the stored text ends at each place in the digits
        for quote in QUOTED_A_DIGEST {
            for kept in 1..=12 {
                let name = "n".repeat(500 - "ValueError: ".len() - quote.len() - kept);
                let error = import_error(format!("{name}{quote}0123456789ab…) and so on"));
                let stored = ownhealth_core::jobs::JobError::from(error).text();
                assert!(stored.ends_with(&"0123456789ab"[..kept]), "{stored}");
                assert_eq!(
                    error_without_digest(&stored),
                    format!("ValueError: {name}{quote}…"),
                    "{kept} digits kept"
                );
            }
        }
    }

    #[test]
    fn a_minor_s_import_error_names_no_single_fact() {
        let told = |problems: &str| error_for_a_minor(&format!("ValueError: a.json{INVALID_FILE}{problems}"));
        let fixed = format!("ValueError: a.json{INVALID_FILE}{MINOR_FACT_PROBLEM}");
        for problems in [
            "$.facts[0].id: duplicate fact id f_1",
            "$.facts[7].variants[0]: a carrier fact from chip_imputed rests on an imputed site",
            "$.facts[0].id: duplicate fact id f_1\n- $.facts[3].gene: not an HGNC gene symbol\n- $.files[0]: no index",
            "$.structural_facts[2].sv_type: a structural variant names its type",
            "$.facts: 3 is not of type \"array\"",
            // cut short where the job keeps its first 500 characters
            "$.fac",
            "",
        ] {
            assert_eq!(told(problems), fixed, "{problems}");
        }
        // what is wrong with the file itself stays, and so does any other error
        let own = "$.assay.type: \"x\" is not one of the assays";
        assert_eq!(told(own), format!("ValueError: a.json{INVALID_FILE}{own}"));
        assert_eq!(
            told(&format!("{own}\n- $.facts[1].gene: not an HGNC gene symbol")),
            format!("ValueError: a.json{INVALID_FILE}{own}\n- {MINOR_FACT_PROBLEM}")
        );
        for text in ["ValueError: a.json: not valid JSON (EOF)", ""] {
            assert_eq!(error_for_a_minor(text), text);
        }
    }
}
