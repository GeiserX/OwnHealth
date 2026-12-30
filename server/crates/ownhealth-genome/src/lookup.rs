//! What the person's genome says at one position (genomics.md 3, 5; mcp.md 5.5; `genome/lookup.py`).
//!
//! Every answer carries a `call_state` per source, one of exactly `CALL_STATES`:
//!
//! | state        | WGS / WES                                              | chip                               |
//! |--------------|--------------------------------------------------------|------------------------------------|
//! | alt / ref    | genotype in the calls VCF, or a gVCF block passing GQ  | genotype in the chip VCF           |
//! | no_call      | `./.`; or a variant-only VCF with no record (reason)   | probed (site list) but not called  |
//! | not_on_array | never                                                  | not probed by this array           |
//! | not_covered  | no gVCF block, a block below GQ/DP, or a not_assessed  | never                              |
//! |              | gene in the coverage map                               |                                    |
//!
//! The VCFs are read from the blob store with noodles, indexes passed explicitly (blob names are
//! hashes). Sensitive genes are gated here too, so a raw lookup cannot bypass the opt-in (mcp.md 9.7).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::LazyLock;

use ownhealth_core::blobs::{BlobError, BlobOwner, BlobReader, BlobStore};
use ownhealth_core::pyjson::py_isoformat_utc;
use ownhealth_core::{Error, Result};
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::findings::{
    CoverageRow, DatasetRow, FindingRow, coverage_rows, coverage_short, current_datasets, score_refusal, truthy,
    visible_rows,
};
use crate::ingest::label_flags;
use crate::schema::{int_of, py_repr, variant_extent};
use crate::sensitive::{
    GeneSpan, carrier_spans_overlapping, norm_chrom, pgx_site_at, pgx_site_by_rsid, spans_overlapping,
};
use crate::vcf::{Query, Record, UNKNOWN_REACH, VcfFile, is_breakend_alt};
use crate::{CALL_STATES, Gate, VariantQuery, blocking};

pub const MAX_REGION_BP: i64 = 1_000_000;
/// The last position of the longest GRCh38 chromosome (chr1). A query past it is bad input whatever the
/// files hold: asked of a file, it fails only on a contig the file knows, which would tell whether a
/// withheld record put that contig there.
pub use crate::vcf::GRCH38_MAX_POS;
/// How far before a site, near a withheld span, a lookup of a dataset imported before the stored record
/// extents looks for a withheld record that starts earlier and covers the site (a deletion sized by SVLEN
/// is indexed at its start alone). A scanned dataset checks its stored extents instead, with no limit.
pub const LOOKBACK_BP: i64 = 1_000_000;
/// While the gate withholds a gene, every site within this many bases of its padded span answers
/// withheld for every genome, before any file is read: a hidden record shorter than this can then never
/// change the answer at a site. Region answers clip the same flank.
pub const FLANK_BP: i64 = 100_000;
/// The flank of the carrier-panel genes under the minor gate. The sensitive genes keep `FLANK_BP` under
/// the minor gate too.
pub const MINOR_CARRIER_FLANK_BP: i64 = 10_000;
pub const PAGE: usize = 50;
pub const MIN_GQ: f64 = 20.0;
pub const MIN_DP: f64 = 8.0;
pub const UNKNOWN_NOTE: &str = "not_on_array and not_covered mean unknown, not negative.";
const ONE_POSITION_NOTE: &str = "This lookup covers one position; it does not test other variants of the gene.";
const WITHHELD_MINOR_NOTE: &str = "Withheld: the minor rule keeps this site back until the person is an adult.";
const WITHHELD_SENSITIVE_NOTE: &str =
    "Withheld: this site is in or near a sensitive gene and the profile's opt-in for this surface is off.";
const REGION_RECORDS_NOTE: &str =
    "Region answers list the records in the VCF; a position with no record is not listed.";
const REGION_NO_VCF_NOTE: &str = "A source without a VCF on file is not part of region answers.";
const REGION_SPANNING_NOTE: &str = "A record that reaches into a withheld gene is withheld too, wherever it starts.";
const REGION_UNREADABLE_NOTE: &str =
    "A record in this region is too long to read and is not listed, so this answer is incomplete.";

/// In every answer of a closed gate, whatever the genome holds.
const FINDINGS_NOT_NAMED_NOTE: &str = "While results are withheld from this view, a lookup names no finding, even \
     one that cites this position. The Genome page lists the findings.";

/// The code of a lookup's limitation sentence, so the UI can say it in its language; "" for a
/// sentence with none. MCP keeps sending the English sentence.
pub fn limitation_code(text: &str) -> &'static str {
    [
        (UNKNOWN_NOTE, "unknown_not_negative"),
        (ONE_POSITION_NOTE, "one_position"),
        (FINDINGS_NOT_NAMED_NOTE, "findings_not_named"),
        (WITHHELD_MINOR_NOTE, "withheld_minor"),
        (WITHHELD_SENSITIVE_NOTE, "withheld_sensitive"),
        (REGION_RECORDS_NOTE, "region_records"),
        (REGION_NO_VCF_NOTE, "region_no_vcf"),
        (REGION_SPANNING_NOTE, "region_spanning"),
        (REGION_UNREADABLE_NOTE, "region_unreadable"),
    ]
    .into_iter()
    .find(|(t, _)| *t == text)
    .map_or("", |(_, c)| c)
}
const CHIP: [&str; 2] = ["chip", "chip_imputed"];
const BLOCK_ALTS: [&str; 2] = ["<NON_REF>", "<*>"];

/// What one dataset's stored record extents say at a site (a closed gate only).
#[derive(Debug, Clone, Copy, Default)]
struct Stored {
    /// The import (or the backfill) stored the dataset's extents; else the lookup looks back.
    scanned: bool,
    /// A stored withheld record of the calls VCF covers the site.
    in_calls: bool,
    /// A stored withheld record of the gVCF covers the site.
    in_gvcf: bool,
}

#[allow(clippy::expect_used)]
fn re(p: &str) -> Regex {
    // Only the fixed patterns in this module call this helper.
    Regex::new(p).expect("a constant regex")
}

// Python's `$` also matches before one final newline; `\n?\z` keeps that.
static RSID: LazyLock<Regex> = LazyLock::new(|| re(r"^rs\d+\n?\z"));
static REGION: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(chr[0-9XYMT]+):(\d+)-(\d+)\n?\z"));
static HGVS_G: LazyLock<Regex> = LazyLock::new(|| re(r"^(NC_\d+\.\d+):g\.(\d+)([ACGT])>([ACGT])\n?\z"));

/// A lookup that cannot be answered: `code` is stable (rsid_unknown, hgvs_unresolved,
/// region_too_large, bad_input, no_genome).
#[derive(Debug, Clone, PartialEq)]
pub struct GenomeQueryError {
    pub code: &'static str,
    pub message: String,
    pub fix: Option<String>,
}

impl fmt::Display for GenomeQueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GenomeQueryError {}

impl GenomeQueryError {
    pub fn new(code: &'static str, message: impl Into<String>, fix: Option<&str>) -> GenomeQueryError {
        GenomeQueryError {
            code,
            message: message.into(),
            fix: fix.map(str::to_string),
        }
    }

    /// `{"code", "message", "fix"}` as the API and MCP answer it.
    pub fn as_value(&self) -> Value {
        json!({"code": self.code, "message": self.message, "fix": self.fix})
    }
}

/// Core errors outside, query errors inside: `lookup(...).await?` then match the inner result.
pub type Answer = std::result::Result<Value, GenomeQueryError>;

fn bad(message: impl Into<String>) -> GenomeQueryError {
    GenomeQueryError::new("bad_input", message, None)
}

/// A raw file the dataset row names but the store lost is the server's fault, not a 404: the person
/// gets "the server failed" and the operator's log says a raw genome file is missing.
fn raw_reader(blobs: &BlobStore, owner: BlobOwner, sha: &str) -> Result<BlobReader> {
    blobs.open_seek(owner, sha).map_err(|e| match e {
        BlobError::NotFound => Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "a raw genome file is missing from the blob store",
        )),
        e => e.into(),
    })
}

/// A tabix reader over the stored blobs, read in place: a sealed genome file is decrypted record
/// by record as the lookup seeks, never copied whole to disk.
struct Opened {
    vf: VcfFile,
}

fn open(blobs: &BlobStore, owner: BlobOwner, data: &str, index: &str) -> Result<Opened> {
    let vf = VcfFile::from_readers(raw_reader(blobs, owner, data)?, raw_reader(blobs, owner, index)?)?;
    Ok(Opened { vf })
}

fn is_block(rec: &Record) -> bool {
    rec.is_block()
}

/// A FORMAT value as pysam typed it: an integer, else a float, else null.
fn sample_number(rec: &Record, key: &str) -> Value {
    let Some(raw) = rec.sample_value(key) else {
        return Value::Null;
    };
    let first = raw.split(',').next().unwrap_or_default();
    if let Ok(i) = first.parse::<i64>() {
        return json!(i);
    }
    first
        .parse::<f64>()
        .ok()
        .filter(|f| f.is_finite())
        .map_or(Value::Null, |f| json!(f))
}

fn insert(map: &mut Map<String, Value>, key: &str, value: Value) {
    map.insert(key.into(), value);
}

/// call_state, genotype and depth from the first sample of one VCF record.
fn from_record(rec: &Record, basis: &str) -> Map<String, Value> {
    let mut out = Map::new();
    if rec.sample.is_none() {
        insert(&mut out, "call_state", json!("no_call"));
        insert(&mut out, "basis", json!(basis));
        insert(&mut out, "reason", json!("no_sample_in_vcf"));
        return out;
    }
    let (gt, phased) = rec.genotype();
    let state = if gt.iter().any(Option::is_none) {
        "no_call"
    } else if gt.iter().all(|a| *a == Some(0)) {
        "ref"
    } else {
        "alt"
    };
    let alleles = rec.alleles();
    let sep = if phased { "|" } else { "/" };
    let genotype = gt
        .iter()
        .map(|a| match a {
            Some(i) if *i < alleles.len() => alleles[*i],
            _ => ".",
        })
        .collect::<Vec<_>>()
        .join(sep);
    let zygosity = if state != "alt" {
        if state == "ref" { "ref" } else { "unknown" }
    } else if gt.len() == 1 {
        "hemi"
    } else if gt.iter().collect::<HashSet<_>>().len() == 1 {
        "hom"
    } else {
        "het"
    };
    let gt_text = gt
        .iter()
        .map(|a| a.map_or_else(|| ".".to_string(), |i| i.to_string()))
        .collect::<Vec<_>>()
        .join(sep);
    insert(&mut out, "call_state", json!(state));
    insert(&mut out, "genotype", json!(genotype));
    insert(&mut out, "gt", json!(gt_text));
    insert(&mut out, "zygosity", json!(zygosity));
    insert(&mut out, "dp", sample_number(rec, "DP"));
    insert(&mut out, "gq", sample_number(rec, "GQ"));
    insert(&mut out, "basis", json!(basis));
    out
}

/// What one file says about a site, reduced while the file is read: only the records that can decide the
/// answer are kept, however many the file has there.
#[derive(Debug, Default)]
struct AtSite {
    /// A record the gate withholds covers the site.
    covered: bool,
    /// A line too long to read covers the site, and the gate does not withhold it.
    unread: bool,
    /// A record that is not withheld starts at the site.
    here: bool,
    /// The first record at the site with the ALT allele asked about, and the first with another one.
    exact: Option<Record>,
    other: Option<Record>,
    /// The first reference block, by position, that covers the site.
    block: Option<Record>,
}

impl AtSite {
    /// Reads the records of one file over `from` to the site.
    fn read(file: &mut VcfFile, gate: &Gate, site: &Site, from: i64) -> Result<AtSite> {
        let mut found = AtSite::default();
        file.for_each(&site.chrom, from, site.pos, |rec| found.add(gate, site, rec))?;
        Ok(found)
    }

    fn add(&mut self, gate: &Gate, site: &Site, rec: Record) {
        let pos = site.pos;
        let covers = rec.pos <= pos && pos <= rec.reach;
        if withheld_record(gate, &site.chrom, &rec) {
            self.covered |= covers;
            return;
        }
        // A line too long to read keeps the site unknown, unless the gate withholds its record: then
        // `covered` decides, as for the same record on a short line, and the answer does not tell the two apart.
        if rec.unreadable {
            self.unread |= covers;
            return;
        }
        self.here |= rec.pos == pos;
        if is_block(&rec) {
            let first = self.block.as_ref().is_none_or(|b| rec.pos < b.pos);
            if first && rec.pos <= pos && pos <= rec.end {
                self.block = Some(rec);
            }
        } else if rec.pos == pos {
            let alt = site.alt_str().filter(|alt| !alt.is_empty());
            let asked = alt.is_some_and(|alt| rec.alts.iter().any(|a| a == alt));
            let slot = if asked { &mut self.exact } else { &mut self.other };
            if slot.is_none() {
                *slot = Some(rec);
            }
        }
    }

    /// The record that answers for the site: the one with the allele asked about, else the first there.
    fn pick(&self) -> Option<&Record> {
        self.exact.as_ref().or(self.other.as_ref())
    }
}

/// A resolved site.
#[derive(Debug, Clone, Default)]
struct Site {
    chrom: String,
    pos: i64,
    reference: Value,
    alt: Value,
    rsid: Value,
    hgvs_c: Value,
    hgvs_p: Value,
    gene: Option<String>,
    /// The last base the variant asked about may cover, from public facts only: the REF bases, a
    /// cited fact's end, or `UNKNOWN_REACH` for a symbolic allele in the curated index (its length is
    /// the person's, not the index's). The gate checks the whole of it before any file is read.
    reach: i64,
}

impl Site {
    fn alt_str(&self) -> Option<&str> {
        self.alt.as_str()
    }

    fn variant(&self, gene: Option<&str>) -> Value {
        json!({
            "chrom": self.chrom,
            "pos": self.pos,
            "ref": self.reference,
            "alt": self.alt,
            "rsid": self.rsid,
            "hgvs_c": self.hgvs_c,
            "hgvs_p": self.hgvs_p,
            "gene": gene,
        })
    }
}

fn status(state: &str, basis: &str, reason: &str) -> Map<String, Value> {
    let mut out = Map::new();
    insert(&mut out, "call_state", json!(state));
    insert(&mut out, "basis", json!(basis));
    insert(&mut out, "reason", json!(reason));
    out
}

fn as_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
}

/// One source's answer at one site. Always returns a call_state in CALL_STATES.
#[allow(clippy::too_many_arguments)]
fn call_at(
    blobs: &BlobStore,
    owner: BlobOwner,
    ds: &DatasetRow,
    site: &Site,
    cited: Option<&Value>,
    cov: Option<&CoverageRow>,
    gate: &Gate,
    stored: Stored,
) -> Result<Map<String, Value>> {
    let (chrom, pos) = (site.chrom.as_str(), site.pos);
    // A record that reaches into a withheld gene is dropped before any record is picked, as in a
    // region answer: a call, a structural variant that starts outside the gene, and a gVCF reference
    // block alike. When a withheld record covers the site, whether it starts here or earlier and in
    // either file, the site reads as unknown: no other record at the position (a call, even 0/0)
    // stands in for it, and no reference block speaks for it, or it would read ref where the person
    // carries the variant. `covered`: such a record is known (the stored extents or either file).
    //
    // A withheld record that starts before the site may cover it. The stored extents say so for a scanned
    // dataset; one imported before them looks back near a withheld span or its flank.
    let from = if stored.scanned
        || flanked_spans(
            gate,
            chrom,
            pos.saturating_sub(LOOKBACK_BP),
            pos.saturating_add(LOOKBACK_BP),
        )
        .is_empty()
    {
        pos
    } else {
        (pos - LOOKBACK_BP).max(1)
    };
    let read = |data: &str, index: &str, from: i64| -> Result<AtSite> {
        AtSite::read(&mut open(blobs, owner, data, index)?.vf, gate, site, from)
    };
    let load_gvcf = || -> Result<Option<AtSite>> {
        match (ds.gvcf.as_deref(), ds.gvcf_tbi.as_deref()) {
            (Some(gvcf), Some(gvcf_tbi)) => Ok(Some(read(gvcf, gvcf_tbi, from)?)),
            _ => Ok(None),
        }
    };
    // Under a closed gate, every raw file is read (and the stored extents checked) before anything
    // answers: a withheld record in the gVCF that covers the site keeps the calls VCF, and the
    // facts file, from answering too. Under an open gate, nothing is withheld, so the gVCF is
    // opened only if direct-call selection needs the fallback.
    let gvcf = if span_reason(gate).is_some() {
        load_gvcf()?
    } else {
        None
    };
    let calls = match (ds.vcf.as_deref(), ds.tbi.as_deref()) {
        (Some(vcf), Some(tbi)) => Some(read(vcf, tbi, from)?),
        _ => None,
    };
    if calls.as_ref().is_some_and(|f| f.unread) || gvcf.as_ref().is_some_and(|f| f.unread) {
        return Ok(status("not_covered", "gvcf_block", "no_reference_block"));
    }
    let covered = stored.in_calls
        || stored.in_gvcf
        || calls.as_ref().is_some_and(|f| f.covered)
        || gvcf.as_ref().is_some_and(|f| f.covered);
    let Some(calls) = calls else {
        // A withheld record covers the site: the site is unknown, and a cited fact does not read in its
        // place, as no call does.
        if covered {
            return Ok(status("not_covered", "gvcf_block", "no_reference_block"));
        }
        // A cited structural fact is gated on its whole span, as a record is (the caller already drops
        // such facts; this keeps the fallback safe on its own).
        if let Some(v) = cited.filter(|v| fact_open(gate, v)) {
            let g = v.get("genotype").cloned().unwrap_or_else(|| json!({}));
            let mut out = Map::new();
            for k in ["gt", "zygosity", "dp", "gq"] {
                insert(&mut out, k, g.get(k).cloned().unwrap_or(Value::Null));
            }
            insert(
                &mut out,
                "call_state",
                g.get("call_state").cloned().unwrap_or(Value::Null),
            );
            insert(&mut out, "basis", json!("facts_file"));
            return Ok(out);
        }
        return Ok(status("not_covered", "absent", "raw_genome_not_on_file"));
    };
    if let Some(rec) = calls.pick().filter(|_| !covered) {
        return Ok(from_record(rec, "vcf"));
    }
    if CHIP.contains(&ds.assay.as_str()) {
        let (Some(sites), Some(sites_tbi)) = (ds.sites.as_deref(), ds.sites_tbi.as_deref()) else {
            return Ok(status("not_on_array", "absent", "not_in_array_calls_no_site_list"));
        };
        let probed = read(sites, sites_tbi, pos)?;
        if probed.unread {
            return Ok(status("not_covered", "gvcf_block", "no_reference_block"));
        }
        // A probed site that reaches into a withheld gene is no site here, like a call.
        if probed.here {
            return Ok(status("no_call", "chip_sites", "probed_not_called"));
        }
        return Ok(status("not_on_array", "chip_sites", "not_probed"));
    }
    if let Some(c) = cov
        && c.state == "not_assessed"
    {
        let reason = c.reason.as_deref().filter(|r| !r.is_empty()).unwrap_or("not_assessed");
        return Ok(status("not_covered", "coverage_map", reason));
    }
    let gvcf = match gvcf {
        Some(found) => Some(found),
        None if span_reason(gate).is_none() => load_gvcf()?,
        None => None,
    };
    // The same check as above, for a gVCF that an open gate reads only here.
    if gvcf.as_ref().is_some_and(|f| f.unread) {
        return Ok(status("not_covered", "gvcf_block", "no_reference_block"));
    }
    let Some(gvcf) = gvcf else {
        return Ok(status("no_call", "absent", "variant_only_vcf_absence_unknown"));
    };
    if let Some(rec) = gvcf.pick().filter(|_| !covered) {
        return Ok(from_record(rec, "gvcf"));
    }
    // A withheld record covers the site (in the calls VCF or here): no reference block speaks for the
    // site either. It reads as a gVCF without a block here, which is unknown.
    if covered {
        return Ok(status("not_covered", "gvcf_block", "no_reference_block"));
    }
    let Some(block) = &gvcf.block else {
        return Ok(status("not_covered", "gvcf_block", "no_reference_block"));
    };
    let mut out = from_record(block, "gvcf_block");
    let dp = if block.sample.is_some() {
        let min_dp = sample_number(block, "MIN_DP");
        if truthy(&min_dp) {
            min_dp
        } else {
            sample_number(block, "DP")
        }
    } else {
        Value::Null
    };
    let is_ref = out.get("call_state") == Some(&json!("ref"));
    let gq = as_f64(out.get("gq")).unwrap_or(0.0);
    let low_dp = dp.as_f64().is_some_and(|d| d < MIN_DP);
    if is_ref && (gq < MIN_GQ || low_dp) {
        insert(&mut out, "call_state", json!("not_covered"));
        insert(&mut out, "reason", json!("block_below_quality"));
        insert(&mut out, "dp", dp);
        return Ok(out);
    }
    if is_ref {
        let r = site.reference.as_str().filter(|r| !r.is_empty()).unwrap_or("N");
        insert(&mut out, "genotype", json!(format!("{r}/{r}")));
    }
    insert(&mut out, "dp", dp);
    Ok(out)
}

fn source_label(ds: &DatasetRow) -> String {
    let generated = ds
        .producer
        .0
        .get("generated_utc")
        .and_then(Value::as_str)
        .filter(|g| !g.is_empty())
        .map_or_else(|| py_isoformat_utc(&ds.imported_at), str::to_string);
    format!("{}-{}", ds.assay, generated.chars().take(10).collect::<String>())
}

fn variants(r: &FindingRow) -> &[Value] {
    r.fact
        .0
        .get("variants")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn matches_query(v: &Value, rsid: Option<&str>, hgvs: Option<&str>) -> bool {
    rsid.is_some_and(|q| !q.is_empty() && v.get("rsid").and_then(Value::as_str) == Some(q))
        || hgvs.is_some_and(|q| {
            !q.is_empty()
                && (v.get("hgvs_c").and_then(Value::as_str) == Some(q)
                    || v.get("hgvs_p").and_then(Value::as_str) == Some(q))
        })
}

/// chrom, pos, ref, alts, gene of a `genome_ref_site` row.
type RefRow = (String, i32, String, Vec<String>, Option<String>);

/// An rsID in the curated index, then among the catalogued drug-response sites. The same for every person.
async fn curated(conn: &mut PgConnection, rsid: &str) -> Result<Option<RefRow>> {
    let row: Option<RefRow> = sqlx::query_as(
        "select chrom, pos, ref, alts, gene from genome_ref_site where rsid = $1 order by chrom, pos limit 1",
    )
    .bind(rsid)
    .fetch_optional(conn)
    .await?;
    let listed = || {
        let s = pgx_site_by_rsid(rsid)?;
        let pos = i32::try_from(s.pos).ok()?;
        Some((
            s.chrom.clone(),
            pos,
            s.reference.clone(),
            s.alts.clone(),
            Some(s.gene.clone()),
        ))
    };
    Ok(row.or_else(listed))
}

/// A site: the person's own facts first (`open`: the variants the gate leaves open), then `curated`.
/// Never a remote lookup. A finding over several sites may cite a withheld one too, so while the gate
/// withholds spans the answer takes the variant's own data from it, and nothing that is the finding's: no
/// gene, id or evidence. Naming some findings and not others would tell which ones cite a withheld site.
async fn resolve(
    conn: &mut PgConnection,
    gate: &Gate,
    open: &[(&FindingRow, &Value)],
    rsid: Option<&str>,
    hgvs: Option<&str>,
) -> Result<std::result::Result<Site, GenomeQueryError>> {
    let rsid = rsid.filter(|r| !r.is_empty());
    if let Some((r, v)) = open.iter().find(|(_, v)| matches_query(v, rsid, hgvs)) {
        let f = |k: &str| v.get(k).cloned().unwrap_or(Value::Null);
        let gene = match rsid {
            _ if span_reason(gate).is_none() => r.gene.clone(),
            Some(rsid) => curated(conn, rsid).await?.and_then(|row| row.4),
            None => None,
        };
        return Ok(Ok(Site {
            chrom: v["chrom"].as_str().unwrap_or_default().into(),
            pos: int_of(v.get("pos")),
            reference: f("ref"),
            alt: f("alt"),
            rsid: f("rsid"),
            hgvs_c: f("hgvs_c"),
            hgvs_p: f("hgvs_p"),
            gene,
            reach: variant_extent(v).1,
        }));
    }
    if let Some(rsid) = rsid {
        let Some((chrom, pos, reference, alts, gene)) = curated(conn, rsid).await? else {
            return Ok(Err(GenomeQueryError::new(
                "rsid_unknown",
                format!("{rsid} is not in the curated rsID index, and remote lookups are off (they leak interest)."),
                Some("Ask by position instead: region chrN:pos-pos (GRCh38)."),
            )));
        };
        let pos = i64::from(pos);
        let reach = if alts
            .iter()
            .any(|a| a.starts_with('<') && !BLOCK_ALTS.contains(&a.as_str()))
        {
            UNKNOWN_REACH
        } else {
            pos + reference.len().max(1) as i64 - 1
        };
        return Ok(Ok(Site {
            chrom,
            pos,
            reference: json!(reference),
            alt: if alts.len() == 1 { json!(alts[0]) } else { Value::Null },
            rsid: json!(rsid),
            gene,
            reach,
            ..Default::default()
        }));
    }
    if let Some(m) = HGVS_G.captures(hgvs.unwrap_or_default())
        && let Ok(pos) = m[2].parse::<i64>()
    {
        return Ok(Ok(Site {
            chrom: m[1].to_string(),
            pos,
            reference: json!(&m[3]),
            alt: json!(&m[4]),
            reach: pos,
            ..Default::default()
        }));
    }
    Ok(Err(GenomeQueryError::new(
        "hgvs_unresolved",
        "Only GRCh38 genomic HGVS (NC_...:g.<pos><ref>>(alt)) or HGVS your own findings cite resolves in v0.1.",
        Some("Ask by rsid or by region chrN:pos-pos."),
    )))
}

/// Whether a fact's variant stays clear of every span the gate withholds and its flank, over its
/// whole extent: from `pos` to its `end` (a structural variant), and at least over its REF bases.
/// A breakend never is.
fn fact_open(gate: &Gate, v: &Value) -> bool {
    // A breakend names a mate that may sit in a withheld gene anywhere, as a raw breakend record does.
    if span_reason(gate).is_some() && v.get("alt").and_then(Value::as_str).is_some_and(is_breakend_alt) {
        return false;
    }
    let Some(chrom) = v["chrom"].as_str().and_then(norm_chrom) else {
        return false;
    };
    let (pos, end) = variant_extent(v);
    flanked_spans(&gate_at(gate, &chrom, pos, end), &chrom, pos, end).is_empty()
}

/// The gate for one variant: at a catalogued drug-response site, which is one base, a minor's gate drops
/// the flank of the carrier-panel genes. A record or a fact that reaches into a withheld gene stays withheld.
fn gate_at(gate: &Gate, chrom: &str, pos: i64, end: i64) -> Gate {
    Gate {
        at_pgx_site: gate.minor && end <= pos && pgx_site_at(chrom, pos).is_some(),
        ..gate.clone()
    }
}

/// Like [`crate::withheld_reason`], but not for a site the finding cites: a lookup gates each site by itself.
fn withheld_by_label(r: &FindingRow, gate: &Gate) -> bool {
    let (sensitive, adult_onset, carrier) = label_flags(&r.fact.0);
    (gate.minor && (sensitive || adult_onset || carrier)) || (sensitive && !gate.sensitive)
}

fn span_reason(gate: &Gate) -> Option<&'static str> {
    if gate.minor {
        return Some("minor");
    }
    (!gate.sensitive).then_some("sensitive")
}

fn withheld(query: &str, why: &str, variant: Value) -> Value {
    let limitation = if why == "minor" {
        WITHHELD_MINOR_NOTE
    } else {
        WITHHELD_SENSITIVE_NOTE
    };
    json!({
        "query": query,
        "variant": variant,
        "calls": [],
        "withheld": format!("withheld_{why}"),
        "annotations": {},
        "cited_by_findings": [],
        "coverage": null,
        "limitations": [limitation, FINDINGS_NOT_NAMED_NOTE],
    })
}

fn unplaced(query: &str, gate: &Gate) -> Answer {
    match span_reason(gate) {
        Some(why) => Ok(withheld(query, why, Value::Null)),
        None => Err(bad("Unrecognised GRCh38 chromosome.")),
    }
}

/// Whether the gate withholds this record: it reaches into a withheld span or its flank, or it is a
/// breakend, whose mate may sit in a withheld gene anywhere in the genome (breakends are not parsed
/// further). The exception for a catalogued drug-response site holds for a record that is that one base
/// alone, wherever the query is, as for a fact. A reference block (one REF base and no ALT allele in its
/// genotype) spans many bases by design and tells of no variant, so it keeps the gate of the site asked about.
fn withheld_record(gate: &Gate, chrom: &str, rec: &Record) -> bool {
    if span_reason(gate).is_none() {
        return false;
    }
    if rec.breakend {
        return true;
    }
    let reference_block = !rec.unreadable
        && is_block(rec)
        && rec.reference.len() <= 1
        && rec.genotype().0.iter().flatten().all(|a| *a == 0);
    let spans = if reference_block {
        flanked_spans(gate, chrom, rec.pos, rec.reach)
    } else {
        flanked_spans(&gate_at(gate, chrom, rec.pos, rec.reach), chrom, rec.pos, rec.reach)
    };
    !spans.is_empty()
}

/// The spans this gate withholds whose flank reaches [start, end], each with its flank: `FLANK_BP` for
/// the sensitive genes, and under the minor gate `MINOR_CARRIER_FLANK_BP` for the carrier-panel genes (none
/// at a catalogued drug-response site, see `gate_at`).
fn flanked_spans(gate: &Gate, chrom: &str, start: i64, end: i64) -> Vec<(&'static GeneSpan, i64)> {
    if span_reason(gate).is_none() {
        return Vec::new();
    }
    let near = |flank: i64| (start.saturating_sub(flank), end.saturating_add(flank));
    let (s, e) = near(FLANK_BP);
    let mut hits: Vec<(&'static GeneSpan, i64)> = spans_overlapping(chrom, s, e)
        .into_iter()
        .map(|span| (span, FLANK_BP))
        .collect();
    if gate.minor {
        let carrier_flank = if gate.at_pgx_site { 0 } else { MINOR_CARRIER_FLANK_BP };
        let (s, e) = near(carrier_flank);
        hits.extend(
            carrier_spans_overlapping(chrom, s, e)
                .into_iter()
                .map(|span| (span, carrier_flank)),
        );
    }
    hits
}

/// Per dataset, what its stored record extents say at `pos` while the gate withholds spans: whether it
/// was scanned, and whether a stored record that reaches a withheld span or its flank covers the site,
/// in its calls VCF or its gVCF. Postgres reduces the extents to these flags; no extent row is fetched.
/// `gate` is the profile's, not a site's: a stored extent is longer than one base and never a reference
/// block, so the exception for a catalogued drug-response site holds for none of them.
async fn stored_at(
    conn: &mut PgConnection,
    datasets: &[DatasetRow],
    gate: &Gate,
    chrom: &str,
    pos: i64,
) -> Result<HashMap<Uuid, Stored>> {
    if span_reason(gate).is_none() {
        return Ok(HashMap::new());
    }
    let ids: Vec<Uuid> = datasets.iter().map(|d| d.id).collect();
    // Every span and flank the gate withholds on this chromosome: an extent that overlaps one is withheld.
    let (starts, ends): (Vec<i64>, Vec<i64>) = flanked_spans(gate, chrom, 1, i64::MAX)
        .iter()
        .map(|(s, flank)| (s.start.saturating_sub(*flank).max(1), s.end.saturating_add(*flank)))
        .unzip();
    let rows: Vec<(Uuid, bool, bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select d.id, {}, \
         coalesce(bool_or(x.file = 'vcf'), false), coalesce(bool_or(x.file = 'gvcf'), false) \
         from genome_dataset d left join genome_record_extent x on x.dataset_id = d.id and x.chrom = $2 \
         and x.pos <= $3 and x.reach >= $3 and exists (select 1 from \
         unnest(cast($4 as bigint[]), cast($5 as bigint[])) as s(a, b) where x.pos <= s.b and x.reach >= s.a) \
         where d.id = any($1) group by d.id, d.extents_scanned_at, \
         d.extents_scan_version",
        crate::extents::scanned_sql("d")
    )))
    .bind(&ids)
    .bind(chrom)
    .bind(pos)
    .bind(&starts)
    .bind(&ends)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, scanned, in_calls, in_gvcf)| {
            (
                id,
                Stored {
                    scanned,
                    in_calls,
                    in_gvcf,
                },
            )
        })
        .collect())
}

/// The contract: exactly five values, always.
pub(crate) fn check_call_state(call: &Map<String, Value>) -> Result<()> {
    let state = call.get("call_state").and_then(Value::as_str).unwrap_or_default();
    if CALL_STATES.contains(&state) {
        return Ok(());
    }
    // Python raised RuntimeError: an internal error, HTTP 500
    Err(Error::Io(std::io::Error::other(format!(
        "call_state outside the contract: {}",
        call.get("call_state")
            .map_or_else(|| "None".to_string(), Value::to_string)
    ))))
}

/// Calls per source with `call_state` always set; sensitive genes return `withheld_sensitive` (or
/// `withheld_minor`) and no genotype. Reads only; the caller writes the audit row.
pub async fn lookup(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    profile_id: Uuid,
    gate: &Gate,
    q: &VariantQuery<'_>,
) -> Result<Answer> {
    let VariantQuery {
        rsid,
        hgvs,
        region,
        cursor,
    } = *q;
    if [rsid, hgvs, region].iter().filter(|x| x.is_some()).count() != 1 {
        return Ok(Err(bad("Give exactly one of rsid, hgvs or region.")));
    }
    if let Some(r) = rsid
        && !RSID.is_match(r)
    {
        return Ok(Err(bad(format!(
            "{} is not an rsID (rs followed by digits).",
            py_repr(r)
        ))));
    }
    let owner = BlobOwner::Profile(profile_id);
    let datasets = current_datasets(&mut *conn, profile_id, None).await?;
    if datasets.is_empty() {
        return Ok(Err(GenomeQueryError::new(
            "no_genome",
            "No genome data on file for this profile.",
            Some("Import OwnGenome output first."),
        )));
    }
    let current: HashSet<Uuid> = datasets.iter().map(|d| d.id).collect();
    // A finding withheld by its label or gene never participates, even in resolving an identifier. One that is
    // withheld for a site it cites is not dropped whole, or its open sites would show it. Of any finding, a variant
    // that overlaps a protected span or its flank supplies nothing, and its other variants answer as they
    // would without it: the answer about an open site never shows that the finding cites a withheld one.
    let rows: Vec<FindingRow> = visible_rows(&mut *conn, profile_id, None)
        .await?
        .into_iter()
        .filter(|r| current.contains(&r.dataset_id) && !withheld_by_label(r, gate))
        .collect();
    let (open, excluded): (Vec<_>, Vec<_>) = rows
        .iter()
        .flat_map(|r| variants(r).iter().map(move |v| (r, v)))
        .partition(|(_, v)| fact_open(gate, v));
    if let Some(region) = region {
        let (store, gate, region, cursor) = (
            blobs.clone(),
            gate.clone(),
            region.to_string(),
            cursor.map(str::to_string),
        );
        return blocking(move || region_answer(&store, owner, &datasets, &gate, &region, cursor.as_deref())).await;
    }
    let query = rsid.or(hgvs).unwrap_or_default();
    let mut site = match resolve(&mut *conn, gate, &open, rsid, hgvs).await? {
        Ok(s) => s,
        Err(e) => {
            // Only after public resolution fails: an unplaceable-chromosome fact still answers via
            // `unplaced`. Placed excluded facts (in a withheld span or its flank) never alter failed
            // resolution, so a genome with the protected fact and one without answer identically.
            if excluded
                .iter()
                .any(|(_, v)| matches_query(v, rsid, hgvs) && v["chrom"].as_str().and_then(norm_chrom).is_none())
            {
                return Ok(unplaced(query, gate));
            }
            return Ok(Err(e));
        }
    };
    let Some(chrom) = norm_chrom(&site.chrom) else {
        return Ok(unplaced(query, gate));
    };
    site.chrom = chrom;
    if !(1..=GRCH38_MAX_POS).contains(&site.pos) {
        return Ok(Err(bad("The position is past the end of every GRCh38 chromosome.")));
    }
    let site_gate = gate_at(gate, &site.chrom, site.pos, site.reach);
    let span_hits = spans_overlapping(&site.chrom, site.pos, site.pos);
    let gene = site
        .gene
        .clone()
        .filter(|g| !g.is_empty())
        .or_else(|| span_hits.first().map(|s| s.gene.clone()));
    let variant = site.variant(gene.as_deref());
    // The whole variant asked about, not its first base: a deletion in the curated index that starts
    // before a withheld gene may reach into it, and the person's own files must not decide that. Its
    // flank too: near a withheld gene the answer is the same for every genome, whatever records it hides.
    let why = if flanked_spans(&site_gate, &site.chrom, site.pos, site.reach.max(site.pos)).is_empty() {
        None
    } else {
        span_reason(gate)
    };
    if let Some(why) = why {
        return Ok(Ok(withheld(query, why, variant)));
    }

    let cited_rows: Vec<(&FindingRow, &Value)> = open
        .into_iter()
        .filter(|(_, v)| {
            v["chrom"].as_str().and_then(norm_chrom).as_ref() == Some(&site.chrom) && int_of(v.get("pos")) == site.pos
        })
        .collect();
    let mut cov_by_ds: HashMap<Uuid, CoverageRow> = HashMap::new();
    if let Some(g) = &gene {
        let ids: Vec<Uuid> = current.iter().copied().collect();
        for c in coverage_rows(&mut *conn, &ids).await? {
            if c.target.to_uppercase() == g.to_uppercase() {
                cov_by_ds.insert(c.dataset_id, c);
            }
        }
    }
    let stored = stored_at(&mut *conn, &datasets, gate, &site.chrom, site.pos).await?;
    let per_source: Vec<(DatasetRow, Option<Value>, Option<CoverageRow>, Stored)> = datasets
        .iter()
        .map(|ds| {
            let cited = cited_rows
                .iter()
                .find(|(r, _)| r.dataset_id == ds.id)
                .map(|(_, v)| (*v).clone());
            let at = stored.get(&ds.id).copied().unwrap_or_default();
            (ds.clone(), cited, cov_by_ds.get(&ds.id).cloned(), at)
        })
        .collect();
    let (store, at) = (blobs.clone(), site.clone());
    let answers = blocking(move || {
        per_source
            .iter()
            .map(|(ds, cited, cov, stored)| {
                call_at(
                    &store,
                    owner,
                    ds,
                    &at,
                    cited.as_ref(),
                    cov.as_ref(),
                    &site_gate,
                    *stored,
                )
            })
            .collect::<Result<Vec<_>>>()
    })
    .await?;
    let mut calls = Vec::new();
    for (ds, call) in datasets.iter().zip(answers) {
        check_call_state(&call)?;
        let mut entry = Map::new();
        insert(&mut entry, "source", json!(source_label(ds)));
        insert(&mut entry, "assay", json!(ds.assay));
        entry.extend(call);
        insert(&mut entry, "src", json!(ds.src_id));
        calls.push(Value::Object(entry));
    }
    let clinvar = cited_rows
        .iter()
        .find(|(_, v)| v.get("clinvar_variation_id").is_some_and(truthy))
        .map(|(r, v)| {
            // The evidence is the finding's, over all its sites; the record's id is the variant's own.
            let ev = r
                .fact
                .0
                .get("evidence")
                .filter(|_| span_reason(gate).is_none())
                .cloned()
                .unwrap_or_else(|| json!({}));
            // the words on a score that does not apply can quote its position
            let refused = score_refusal(&r.category, &r.fact.0).is_some();
            json!({
                "variation_id": v["clinvar_variation_id"],
                "stars": ev.get("clinvar_stars").cloned().unwrap_or(Value::Null),
                "native": ev.get("native").filter(|_| !refused).cloned().unwrap_or(Value::Null),
            })
        });
    let newest_cov = datasets.first().and_then(|d| cov_by_ds.get(&d.id));
    let mut limitations = Vec::new();
    if calls
        .iter()
        .any(|c| matches!(c["call_state"].as_str(), Some("not_on_array" | "not_covered")))
    {
        limitations.push(UNKNOWN_NOTE.to_string());
    }
    limitations.push(ONE_POSITION_NOTE.into());
    if span_reason(gate).is_some() {
        limitations.push(FINDINGS_NOT_NAMED_NOTE.into());
    }
    let cited: BTreeSet<&str> = cited_rows
        .iter()
        .filter(|_| span_reason(gate).is_none())
        .map(|(r, _)| r.fact_id.as_str())
        .collect();
    Ok(Ok(json!({
        "query": query,
        "variant": variant,
        "calls": calls,
        "withheld": null,
        "annotations": clinvar.map_or_else(|| json!({}), |c| json!({"clinvar": c})),
        "cited_by_findings": cited.into_iter().collect::<Vec<_>>(),
        "coverage": newest_cov.map_or(Value::Null, coverage_short),
        "limitations": limitations,
    })))
}

fn subtract(start: i64, end: i64, cuts: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut sorted = cuts.to_vec();
    sorted.sort_unstable();
    let mut parts = vec![(start, end)];
    for (cs, ce) in sorted {
        let mut next = Vec::new();
        for (s, e) in parts {
            if ce < s || cs > e {
                next.push((s, e));
                continue;
            }
            if s < cs {
                next.push((s, cs - 1));
            }
            if ce < e {
                next.push((ce + 1, e));
            }
        }
        parts = next;
    }
    parts
}

/// Python's `int(text)`: surrounding whitespace, a sign and `_` between digits.
fn py_int(text: &str) -> Option<i64> {
    let t = text.trim();
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    let clean: String = digits.chars().filter(|c| *c != '_').collect();
    if !clean.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    clean.parse::<i64>().ok().map(|v| sign * v)
}

/// The bounds of Python's `records[offset : offset + PAGE]` over `n` records.
fn py_range(n: i64, offset: i64) -> std::ops::Range<i64> {
    let norm = |i: i64| if i < 0 { (n + i).max(0) } else { i.min(n) };
    norm(offset)..norm(offset.saturating_add(PAGE as i64))
}

/// Hands the items of `sources` to `each` in the order of `pos`, a tie in the order of the sources. Each
/// source gives its own items in that order, one at a time through `next`, so one item per source is held.
fn merge<S, T>(
    sources: &mut [S],
    mut next: impl FnMut(&mut S) -> Result<Option<T>>,
    pos: impl Fn(&T) -> i64,
    mut each: impl FnMut(&S, T),
) -> Result<()> {
    let mut heads = Vec::with_capacity(sources.len());
    for source in sources.iter_mut() {
        heads.push(next(source)?);
    }
    loop {
        let first = heads
            .iter()
            .enumerate()
            .filter_map(|(i, head)| head.as_ref().map(|item| (pos(item), i)))
            .min();
        let Some((_, i)) = first else {
            return Ok(());
        };
        if let Some(item) = heads[i].take() {
            each(&sources[i], item);
        }
        heads[i] = next(&mut sources[i])?;
    }
}

/// The calls of one file in the open parts of a region, under one of the names it has for the chromosome.
struct RegionCalls<'a> {
    ds: &'a DatasetRow,
    label: String,
    file: VcfFile,
    name: String,
    parts: std::slice::Iter<'a, (i64, i64)>,
    /// The part being read.
    now: Option<((i64, i64), Query)>,
}

impl RegionCalls<'_> {
    /// The next record that starts in an open part and that the gate does not withhold.
    fn next(&mut self, gate: &Gate, chrom: &str) -> Result<Option<Record>> {
        loop {
            let Some(((s, e), query)) = &mut self.now else {
                let Some(&(s, e)) = self.parts.next() else {
                    return Ok(None);
                };
                self.now = self.file.query(&self.name, s, e)?.map(|q| ((s, e), q));
                continue;
            };
            let Some(rec) = query.next(&mut self.file)? else {
                self.now = None;
                continue;
            };
            let block = !rec.unreadable && is_block(&rec);
            if block || !(*s <= rec.pos && rec.pos <= *e) {
                continue;
            }
            // A structural variant or a long deletion can start outside every withheld span and
            // still reach into one, and a breakend can name a mate inside one: the whole record is
            // withheld, and nothing says it was there.
            if !withheld_record(gate, chrom, &rec) {
                return Ok(Some(rec));
            }
        }
    }
}

/// The records of a region answer, read from every file in one merge.
#[derive(Default)]
struct RegionPage {
    records: Vec<Value>,
    /// How many records the region has, on this page or not.
    total: i64,
    /// A line too long to read starts in the region, and the gate does not withhold it.
    unreadable: bool,
}

/// Reads the region once and keeps the records of `page` alone. It reads on to the end of the region: the
/// next cursor needs the count, and the note about an unreadable line is about the whole region.
fn region_page(
    blobs: &BlobStore,
    owner: BlobOwner,
    datasets: &[DatasetRow],
    gate: &Gate,
    chrom: &str,
    parts: &[(i64, i64)],
    page: &std::ops::Range<i64>,
) -> Result<RegionPage> {
    let mut sources = Vec::new();
    for ds in datasets {
        let (Some(vcf), Some(tbi)) = (ds.vcf.as_deref(), ds.tbi.as_deref()) else {
            continue;
        };
        let file = open(blobs, owner, vcf, tbi)?.vf;
        let names = file.names_for(chrom);
        let mut file = Some(file);
        // Only an older import has two names for one chromosome; each is read through its own reader.
        for name in names {
            let file = match file.take() {
                Some(file) => file,
                None => open(blobs, owner, vcf, tbi)?.vf,
            };
            sources.push(RegionCalls {
                ds,
                label: source_label(ds),
                file,
                name,
                parts: parts.iter(),
                now: None,
            });
        }
    }
    // records at one position come by source label, then in the order of the files
    sources.sort_by(|a, b| a.label.cmp(&b.label));
    let mut out = RegionPage::default();
    merge(
        &mut sources,
        |source| source.next(gate, chrom),
        |rec| rec.pos,
        |source, rec| {
            // Checked after the gate, so the note never tells of a withheld record.
            if rec.unreadable {
                out.unreadable = true;
                return;
            }
            if page.contains(&out.total) {
                let mut entry = Map::new();
                insert(&mut entry, "chrom", json!(chrom));
                insert(&mut entry, "pos", json!(rec.pos));
                insert(&mut entry, "id", json!(rec.id));
                insert(&mut entry, "ref", json!(rec.reference));
                insert(&mut entry, "alts", json!(rec.alts));
                insert(&mut entry, "source", json!(source.label));
                insert(&mut entry, "assay", json!(source.ds.assay));
                entry.extend(from_record(&rec, "vcf"));
                insert(&mut entry, "src", json!(source.ds.src_id));
                out.records.push(Value::Object(entry));
            }
            out.total += 1;
        },
    )?;
    Ok(out)
}

fn region_answer(
    blobs: &BlobStore,
    owner: BlobOwner,
    datasets: &[DatasetRow],
    gate: &Gate,
    region: &str,
    cursor: Option<&str>,
) -> Result<Answer> {
    let Some(m) = REGION.captures(region) else {
        return Ok(Err(bad(
            "A region is chrN:start-end on GRCh38, for example chr19:44905000-44910000.",
        )));
    };
    let Some(chrom) = norm_chrom(&m[1]) else {
        return Ok(unplaced(region, gate));
    };
    let (Ok(start), Ok(end)) = (m[2].parse::<i64>(), m[3].parse::<i64>()) else {
        return Ok(Err(bad("The region end must not be before its start.")));
    };
    if start < 1 || end < start {
        return Ok(Err(bad("The region end must not be before its start.")));
    }
    if end > GRCH38_MAX_POS {
        return Ok(Err(bad("The region is past the end of every GRCh38 chromosome.")));
    }
    if end - start + 1 > MAX_REGION_BP {
        return Ok(Err(GenomeQueryError::new(
            "region_too_large",
            "A region spans at most 1 Mb.",
            Some("Split it into smaller regions."),
        )));
    }
    let offset = match cursor.filter(|c| !c.is_empty()) {
        None => 0,
        Some(c) => match py_int(c) {
            Some(o) => o,
            None => return Ok(Err(bad("Unknown cursor."))),
        },
    };
    let mut clipped = Vec::new();
    let mut cuts = Vec::new();
    if let Some(why) = span_reason(gate) {
        // The span and its flank, as a site lookup withholds them.
        for (s, flank) in flanked_spans(gate, &chrom, start, end) {
            let (cs, ce) = (start.max(s.start - flank), end.min(s.end + flank));
            cuts.push((cs, ce));
            clipped.push(json!({"gene": s.gene, "start": cs, "end": ce, "reason": format!("withheld_{why}")}));
        }
    }
    let parts = subtract(start, end, &cuts);
    let read = |page: std::ops::Range<i64>| region_page(blobs, owner, datasets, gate, &chrom, &parts, &page);
    let next = offset.saturating_add(PAGE as i64);
    // a negative cursor counts from the end, as in Python, so the count comes first
    let page = if offset < 0 {
        read(py_range(read(0..0)?.total, offset))?
    } else {
        read(offset..next)?
    };
    let mut limitations = vec![REGION_RECORDS_NOTE.to_string()];
    if datasets.iter().any(|d| d.vcf.is_none()) {
        limitations.push(REGION_NO_VCF_NOTE.into());
    }
    // Said whenever spans are withheld, whether or not a record was left out, so it reveals none.
    if span_reason(gate).is_some() {
        limitations.push(REGION_SPANNING_NOTE.into());
        limitations.push(FINDINGS_NOT_NAMED_NOTE.into());
    }
    if page.unreadable {
        limitations.push(REGION_UNREADABLE_NOTE.into());
    }
    Ok(Ok(json!({
        "query": region,
        "region": {"chrom": chrom, "start": start, "end": end},
        "records": page.records,
        "clipped": clipped,
        "next_cursor": if next < page.total { json!(next.to_string()) } else { Value::Null },
        "limitations": limitations,
    })))
}

/// A curated rsID row (dbSNP, public data).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RefSite {
    pub rsid: String,
    pub chrom: String,
    pub pos: i32,
    pub reference: String,
    pub alts: Vec<String>,
    pub gene: Option<String>,
}

/// Load curated rsID rows into the index. Returns the count.
pub async fn load_ref_sites(conn: &mut PgConnection, rows: &[RefSite], source: &str) -> Result<usize> {
    for r in rows {
        sqlx::query(
            "insert into genome_ref_site (rsid, chrom, pos, ref, alts, gene, source) values ($1, $2, $3, $4, $5, \
             $6, $7) on conflict (rsid, chrom, pos) do update set ref = excluded.ref, alts = excluded.alts, \
             gene = excluded.gene, source = excluded.source",
        )
        .bind(&r.rsid)
        .bind(norm_chrom(&r.chrom).ok_or_else(|| Error::Invalid("Unrecognised GRCh38 chromosome.".into()))?)
        .bind(r.pos)
        .bind(&r.reference)
        .bind(&r.alts)
        .bind(&r.gene)
        .bind(source)
        .execute(&mut *conn)
        .await?;
    }
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_state_outside_the_contract_is_refused() {
        let mut call = Map::new();
        call.insert("call_state".into(), json!("het"));
        let err = check_call_state(&call).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("outside the contract"), "{err}");
        call.insert("call_state".into(), json!("alt"));
        assert!(check_call_state(&call).is_ok());
    }

    /// At a catalogued site only the carrier flank goes: inside a carrier-panel gene, and within 100 kb of a
    /// sensitive gene, a minor's gate withholds as everywhere else.
    #[test]
    fn a_pgx_site_drops_the_carrier_flank_alone() {
        let minor = Gate::new(true, true);
        let at = gate_at(&minor, "chr6", 18_130_687, 18_130_687);
        assert!(at.at_pgx_site && flanked_spans(&at, "chr6", 18_130_687, 18_130_687).is_empty());
        assert!(!flanked_spans(&minor, "chr6", 18_130_687, 18_130_687).is_empty());
        assert!(!flanked_spans(&at, "chr6", 18_121_000, 18_130_687).is_empty());
        assert!(!flanked_spans(&at, "chr7", 117_559_590, 117_559_590).is_empty());
        let brca = spans_overlapping("chr17", 43_100_000, 43_100_000)
            .first()
            .map_or(0, |s| s.start);
        assert!(!flanked_spans(&at, "chr17", brca - FLANK_BP, brca - FLANK_BP).is_empty());
        for (gate, pos, end) in [
            (&minor, 18_130_688, 18_130_688),
            (&minor, 18_130_687, 18_130_688),
            (&Gate::new(false, false), 18_130_687, 18_130_687),
        ] {
            assert!(!gate_at(gate, "chr6", pos, end).at_pgx_site, "{gate:?} {pos}-{end}");
        }
    }

    /// At a catalogued site the record's own extent decides, not the site asked about; a reference block
    /// keeps the site's gate.
    #[test]
    fn a_pgx_site_opens_one_base_records_and_blocks_alone() {
        let minor = Gate::new(true, true);
        let at = gate_at(&minor, "chr6", 18_130_687, 18_130_687);
        let hidden = |gate: &Gate, line: &str| {
            let rec = Record::parse(line).unwrap_or_else(|| unreachable!());
            withheld_record(gate, "chr6", &rec)
        };
        let block = "chr6\t18130600\t.\tN\t<NON_REF>\t.\t.\tEND=18130800\tGT\t0/0";
        assert!(!hidden(&at, block) && hidden(&minor, block));
        for (line, want) in [
            ("chr6\t18130600\t.\tN\t<NON_REF>\t.\t.\tEND=18130800\tGT\t./.", false),
            ("chr6\t18130600\t.\tN\t<NON_REF>\t.\t.\tEND=18130800\tGT\t0/1", true),
            ("chr6\t18130687\t.\tT\tC\t.\t.\t.\tGT\t0/1", false),
            ("chr6\t18130687\t.\tT\t.\t.\t.\t.\tGT\t0/0", false),
            ("chr6\t18130687\t.\tTA\t.\t.\t.\t.\tGT\t0/0", true),
            ("chr6\t18130687\t.\tT\tC,<NON_REF>\t.\t.\t.\tGT\t0/1", false),
            ("chr6\t18130687\t.\tTA\tT\t.\t.\t.\tGT\t0/1", true),
            ("chr6\t18130686\t.\tGT\tG\t.\t.\t.\tGT\t0/1", true),
            ("chr6\t18130687\t.\tT\t<DEL>\t.\t.\tSVLEN=-50\tGT\t0/1", true),
            ("chr6\t18130687\t.\tT\tG]chr9:5]\t.\t.\t.\tGT\t0/1", true),
        ] {
            assert_eq!(hidden(&at, line), want, "{line}");
        }
        // The profile's own gate gives the same answer for a one-base record.
        assert!(!hidden(&minor, "chr6\t18130687\t.\tT\tC\t.\t.\t.\tGT\t0/1"));
    }

    #[test]
    fn records_parse_like_pysam() {
        let rec = Record::parse("chr10\t94781859\trs4244285\tG\tA\t50\tPASS\t.\tGT:DP:GQ\t0/1:30:60");
        let rec = rec.unwrap_or_else(|| Record::parse("x\t1\t.\tA\t.\t.\t.\t.").unwrap_or_else(|| unreachable!()));
        let out = from_record(&rec, "vcf");
        assert_eq!(out["genotype"], "G/A");
        assert_eq!(out["zygosity"], "het");
        assert_eq!(out["gq"], 60);
        let block = Record::parse("chr1\t100\t.\tN\t<NON_REF>\t50\tPASS\tEND=180\tGT:DP:GQ:MIN_DP\t0/0:4:8:4");
        let block = block.unwrap_or_else(|| unreachable!());
        assert!(is_block(&block) && block.end == 180);
        let hemi = Record::parse("chrX\t5\t.\tA\tG\t.\t.\t.\tGT\t1").unwrap_or_else(|| unreachable!());
        assert_eq!(from_record(&hemi, "vcf")["zygosity"], "hemi");
        let nocall = Record::parse("chr3\t5\t.\tA\tG\t.\t.\t.\tGT\t./.").unwrap_or_else(|| unreachable!());
        assert_eq!(from_record(&nocall, "vcf")["call_state"], "no_call");
        assert_eq!(from_record(&nocall, "vcf")["genotype"], "./.");
    }

    #[test]
    fn subtraction_and_paging() {
        assert_eq!(subtract(1, 100, &[(10, 20), (50, 200)]), vec![(1, 9), (21, 49)]);
        assert_eq!(py_range(120, 100), 100..120);
        assert_eq!(py_range(120, 0), 0..50);
        assert_eq!(py_range(120, 200), 120..120);
        assert!(py_range(120, -30).is_empty());
        assert_eq!(py_range(120, -70), 50..100);
        assert_eq!(py_int(" 50 "), Some(50));
        assert_eq!(py_int("x"), None);
    }

    /// Items of a merge that count how many of them are in memory.
    struct Held {
        pos: i64,
        _alive: std::rc::Rc<()>,
    }

    #[test]
    fn a_merge_holds_one_item_of_each_source_and_keeps_the_order() -> Result<()> {
        let alive = std::rc::Rc::new(());
        // three files with one name each; two of them have records at the same positions
        let mut sources: Vec<(&str, std::ops::Range<i64>)> = vec![("a", 0..400), ("b", 0..400), ("c", 390..800)];
        let (mut got, mut most) = (Vec::new(), 0);
        merge(
            &mut sources,
            |source| {
                let _alive = std::rc::Rc::clone(&alive);
                Ok(source.1.next().map(|pos| Held { pos, _alive }))
            },
            |item| item.pos,
            |source, item| {
                most = most.max(std::rc::Rc::strong_count(&alive) - 1);
                got.push((item.pos, source.0));
            },
        )?;
        assert!(most <= 3, "{most} records in memory for 3 files");
        let mut want: Vec<(i64, &str)> = (0..400).flat_map(|pos| [(pos, "a"), (pos, "b")]).collect();
        want.extend((390..800).map(|pos| (pos, "c")));
        want.sort_unstable();
        assert_eq!(got, want);
        Ok(())
    }
}
