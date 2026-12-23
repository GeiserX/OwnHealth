//! The ClinVar diff (genomics.md 9): which ClinVar records a person carries, what changed since the
//! last release we compared, and which of those changes become a review item.
//!
//! [`diff_release`] reads a GRCh38 ClinVar VCF from a local path (bgzipped or plain) and, for every
//! current genome dataset, merge-joins it by sorted position with the dataset's calls VCF, or with
//! the alt sites its facts cite when it has no VCF. Only records whose exact allele the person carries
//! are kept, as the dataset's `clinvar_carried` snapshot. Both files stream: memory stays flat
//! whatever their size.
//!
//! The baseline is the facts themselves on the first run (a P/LP fact and its `clinvar_stars`; any
//! other carried site counts as not reported), then the previous compared release (its snapshot, empty
//! when the person carried nothing in it; `genome_dataset.clinvar_compared` holds its date). Three things alert, as a
//! `genome_reinterpretation` review item: an upgrade to P/LP with at least 1 star, a downgrade of a
//! P/LP the person was shown, and any change in an ACMG SF gene. Everything else is a silent event.
//! The review item names nothing: it reads "a result you carry changed" (or "a withheld result
//! changed" behind the sensitive switch), and a chip result adds "worth a clinical test". The gene
//! and both classes are read from `GET /genome/events`, where the reader's own gate decides at read
//! time. An alert about a change the minor rule keeps back stays stored and does not show while the
//! person is a minor ([`alert_shown`]).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, Read};
use std::path::Path;
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::access::{Profile, get_profile, majority, today};
use ownhealth_core::blobs::{BlobOwner, BlobReader, BlobStore};
use ownhealth_core::review::{ReviewItem, ReviewItemIn, create_item};
use ownhealth_core::{Error, Result};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::blocking;
use crate::sensitive::{acmg_sf_genes, carrier_spans_overlapping, is_sensitive_gene, norm_chrom, sensitive_gene_at};
use crate::vcf::{MAX_LINE, Record};

const WORDING: &str = include_str!("../../../../data/genome/clinvar_alerts.json");
/// The review item of a change that alerts.
pub const ALERT_KIND: &str = "genome_reinterpretation";
/// An upgrade alerts from this many ClinVar review stars.
pub const ALERT_MIN_STARS: i16 = 1;
/// A dataset's frozen baseline row for a record no comparison has told yet, because only withdrawn
/// findings named it at the dataset's first comparison: the genome file stays its baseline, so the
/// first comparison after a restore reads it as a first comparison would. Never a classification:
/// the current-classification read skips it.
const FACTS_BASELINE: &str = "ownhealth:facts_file";
/// A dataset's frozen baseline row for a record that was absent from the previous compared release
/// when only withdrawn findings named it: after a restore it is still compared as absent before
/// rather than against the intervening release's classification in `clinvar_carried`.
const ABSENT_BASELINE: &str = "ownhealth:absent";
/// Stands for the chromosome of a frozen baseline row without a place that only findings kept back from a minor hold.
/// The findings that show are compared as if the row were gone. Once the person is of age it counts for everyone.
const KEPT_BACK_PLACE: &str = "ownhealth:kept_back";

#[derive(Clone)]
struct BaselineRow {
    significance: String,
    stars: i16,
    release_date: Option<NaiveDate>,
    site: Option<(String, i64, String, String)>,
    /// See [`KEPT_BACK_PLACE`].
    kept_back: bool,
}

struct SnapshotRow {
    variation_id: i64,
    gene: Option<String>,
    significance: String,
    stars: i16,
    chrom: String,
    pos: i64,
    ref_allele: String,
    alt_allele: String,
}
/// Fact categories that state a P/LP variant.
pub const PLP_CATEGORIES: [&str; 3] = ["monogenic_pathogenic", "acmg_sf", "carrier"];
pub const EVENT_KINDS: [&str; 7] = [
    "upgraded_to_plp",
    "downgraded_from_plp",
    "stars_changed",
    "became_conflicting",
    "vus_resolved",
    "significance_changed",
    "new_assertion_on_carried_variant",
];

static TEMPLATES: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str::<Value>(WORDING)
        .ok()
        .and_then(|v| v.get("templates").and_then(Value::as_object).cloned())
        .unwrap_or_default()
});
static SF_GENES: LazyLock<BTreeSet<String>> = LazyLock::new(acmg_sf_genes);

/// Every es/en template of the alerts, as (key, lang, text), for the wording lint.
pub fn templates() -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for (k, t) in TEMPLATES.iter() {
        for (lang, s) in t.as_object().into_iter().flatten() {
            out.push((k.clone(), lang.clone(), s.as_str().unwrap_or_default().to_string()));
        }
    }
    out
}

/// The review item's sentence in every registry language, `summary_<lang>`, and `summary` in English
/// for the readers of items written before the registry (the UI reads `summary_<lang>` first).
fn with_summaries(payload: &mut Value, withheld: bool, unconfirmed: bool) {
    payload["summary"] = json!(review_summary(withheld, unconfirmed, "en"));
    for lang in ownhealth_core::langs::LANGS {
        payload[format!("summary_{lang}")] = json!(review_summary(withheld, unconfirmed, lang));
    }
}

fn tpl(key: &str, lang: &str) -> String {
    ownhealth_core::langs::lookup(lang, |l| {
        TEMPLATES.get(key).and_then(|t| t.get(l)).and_then(Value::as_str)
    })
    .unwrap_or(key)
    .to_string()
}

// ------------------------------------------------------------- policy ----

/// The ClinVar significance as one of plp, vus, conflicting, blb or other (CLNSIG, first term).
pub fn class_of(significance: &str) -> &'static str {
    let s = significance.trim().to_ascii_lowercase().replace(' ', "_");
    let first = s.split(['|', ',']).next().unwrap_or_default();
    if first.starts_with("pathogenic") || first.starts_with("likely_pathogenic") {
        "plp"
    } else if first.starts_with("conflicting") {
        "conflicting"
    } else if first.starts_with("uncertain") {
        "vus"
    } else if first.starts_with("benign") || first.starts_with("likely_benign") {
        "blb"
    } else {
        "other"
    }
}

/// ClinVar's review stars from CLNREVSTAT
/// (https://www.ncbi.nlm.nih.gov/clinvar/docs/review_status/).
pub fn stars_of(review_status: &str) -> i16 {
    let r = review_status.to_ascii_lowercase().replace(' ', "_");
    if r.contains("practice_guideline") {
        4
    } else if r.contains("expert_panel") {
        3
    } else if r.contains("multiple_submitters") && r.contains("no_conflicts") {
        2
    } else if r.starts_with("criteria_provided") {
        1
    } else {
        0
    }
}

/// What was known about a carried record before this release.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Before {
    /// plp, vus, conflicting, blb or other.
    pub class: &'static str,
    /// None when the facts file did not give the stars.
    pub stars: Option<i16>,
}

/// The event one carried record makes, if any. `old` None means nothing was reported before: on the
/// first run (the facts as baseline) only a P/LP counts, later every new record does.
pub fn event_kind(old: Option<&Before>, new_class: &str, new_stars: i16, first_run: bool) -> Option<&'static str> {
    let Some(o) = old else {
        return if new_class == "plp" {
            Some("upgraded_to_plp")
        } else if first_run {
            None
        } else {
            Some("new_assertion_on_carried_variant")
        };
    };
    Some(match (o.class, new_class) {
        ("plp", "conflicting") => "became_conflicting",
        ("plp", n) if n != "plp" => "downgraded_from_plp",
        (c, "plp") if c != "plp" => "upgraded_to_plp",
        ("vus", "blb") => "vus_resolved",
        (_, "conflicting") if o.class != "conflicting" => "became_conflicting",
        (c, n) if c != n => "significance_changed",
        _ if o.stars.is_some_and(|s| s != new_stars) => "stars_changed",
        _ => return None,
    })
}

/// Whether two CLNSIG values say the same thing: ClinVar's terms, read without case or spacing.
/// Pathogenic and Likely_pathogenic are one class but not the same significance.
pub fn same_significance(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().to_ascii_lowercase().replace(' ', "_");
    norm(a) == norm(b)
}

/// The alert filter: an upgrade to P/LP with at least 1 star, a downgrade of a P/LP the person was
/// shown, any change in an ACMG SF gene.
pub fn alerts(kind: &str, old: Option<&Before>, new_stars: i16, sf_gene: bool, shown_plp: bool) -> bool {
    let was_plp = old.is_some_and(|o| o.class == "plp");
    let class = match kind {
        "upgraded_to_plp" => new_stars >= ALERT_MIN_STARS,
        "downgraded_from_plp" | "became_conflicting" => was_plp && shown_plp,
        _ => false,
    };
    class || sf_gene
}

pub fn is_sf_gene(gene: Option<&str>) -> bool {
    gene.is_some_and(|g| SF_GENES.contains(&g.trim().to_uppercase()))
}

// ------------------------------------------------------------ wording ----

/// What an event says, before the reader's gate decides whether the gene may be named.
#[derive(Debug, Clone, Default)]
pub struct EventText<'a> {
    pub gene: Option<&'a str>,
    pub old: Option<&'a Before>,
    pub new_class: &'a str,
    pub new_stars: i16,
    pub withheld: bool,
    pub unconfirmed: bool,
    /// `old` is None because the previous compared release had no such record, not because the
    /// genome file did not report it (the first run, against the facts).
    pub not_in_previous_release: bool,
}

fn stars_text(n: i16, lang: &str) -> String {
    if n == 1 {
        tpl("stars_one", lang)
    } else {
        tpl("stars_many", lang).replace("{n}", &n.to_string())
    }
}

/// The alert sentence in `lang` (es or en).
pub fn summary(t: &EventText<'_>, lang: &str) -> String {
    let mut s = if t.withheld {
        tpl("withheld", lang)
    } else {
        let old = match t.old {
            None if t.not_in_previous_release => tpl("class_not_in_clinvar", lang),
            None => tpl("class_not_reported", lang),
            Some(o) => {
                let c = tpl(&format!("class_{}", o.class), lang);
                match o.stars {
                    Some(n) => format!("{c} ({})", stars_text(n, lang)),
                    None => c,
                }
            }
        };
        // Same class and stars: ClinVar moved inside the class (Pathogenic to Likely_pathogenic).
        let same = t
            .old
            .is_some_and(|o| o.class == t.new_class && o.stars == Some(t.new_stars));
        let key = match (same, t.gene.is_some()) {
            (false, true) => "named",
            (false, false) => "named_no_gene",
            (true, true) => "named_same_class",
            (true, false) => "named_same_class_no_gene",
        };
        tpl(key, lang)
            .replace("{gene}", t.gene.unwrap_or_default())
            .replace("{new}", &tpl(&format!("class_{}", t.new_class), lang))
            .replace("{stars}", &stars_text(t.new_stars, lang))
            .replace("{old}", &old)
    };
    if t.unconfirmed {
        s.push(' ');
        s.push_str(&tpl("chip", lang));
    }
    s
}

/// Where a reclassified call is made again: OwnGenome, never OwnHealth, which only compares.
pub fn rerun_text(lang: &str) -> String {
    tpl("rerun", lang)
}

/// The review item's sentence in `lang`: it never names the variant, so any reviewer may read it.
pub fn review_summary(withheld: bool, unconfirmed: bool, lang: &str) -> String {
    let mut s = tpl(if withheld { "withheld" } else { "changed" }, lang);
    if unconfirmed {
        s.push(' ');
        s.push_str(&tpl("chip", lang));
    }
    s
}

// -------------------------------------------------------------- files ----

/// (contig rank, POS): chr1-22 are 1-22, X 23, Y 24, M 25. None for any other contig.
pub type Key = (u8, i64);

pub fn contig_rank(chrom: &str) -> Option<u8> {
    let c = norm_chrom(chrom)?;
    match c.get(3..).unwrap_or_default() {
        "X" => Some(23),
        "Y" => Some(24),
        "M" => Some(25),
        n => n.parse::<u8>().ok().filter(|v| (1..=22).contains(v)),
    }
}

/// REF and ALT upper-cased with their shared trailing bases cut (one base kept), so a multiallelic
/// record split into one ALT each still matches: GT>GTT is G>GT.
pub fn trim_alleles(reference: &str, alt: &str) -> (String, String) {
    let (mut r, mut a): (Vec<u8>, Vec<u8>) = (
        reference.trim().to_ascii_uppercase().into_bytes(),
        alt.trim().to_ascii_uppercase().into_bytes(),
    );
    while r.len() > 1 && a.len() > 1 && r.last() == a.last() {
        r.pop();
        a.pop();
    }
    (
        String::from_utf8_lossy(&r).into_owned(),
        String::from_utf8_lossy(&a).into_owned(),
    )
}

fn bad_file(what: &str, message: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("{what}: {message}"))
}

/// A gzipped file or plain text. ClinVar ships `clinvar.vcf.gz` bgzipped, which is a run of gzip
/// members; a copy compressed again with plain `gzip` is one member. The multi-member reader reads both.
fn open_text(path: &Path) -> io::Result<Box<dyn BufRead + Send>> {
    text_reader(File::open(path)?)
}

/// [`open_text`] over any reader read front to back, such as a stored blob: the gzip magic is
/// peeked from the buffer, so nothing is read twice and no copy goes to disk.
fn text_reader(r: impl Read + Send + 'static) -> io::Result<Box<dyn BufRead + Send>> {
    let mut r = io::BufReader::new(r);
    let head = r.fill_buf()?;
    Ok(if head.len() >= 2 && head[..2] == [0x1f, 0x8b] {
        Box::new(io::BufReader::new(flate2::bufread::MultiGzDecoder::new(r)))
    } else {
        Box::new(r)
    })
}

/// One line into `buf`; false at the end. A line longer than 1 MiB is refused.
fn next_line(r: &mut dyn BufRead, buf: &mut String) -> io::Result<bool> {
    buf.clear();
    let n = r.take(MAX_LINE + 1).read_line(buf)?;
    if n as u64 > MAX_LINE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "a line longer than 1 MiB"));
    }
    Ok(n > 0)
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    let s = s.trim();
    NaiveDate::parse_from_str(s, "%Y%m%d")
        .or_else(|_| NaiveDate::parse_from_str(s, "%Y-%m-%d"))
        .ok()
}

/// A ClinVar release, positioned after its header.
struct Release {
    reader: Box<dyn BufRead + Send>,
    date: NaiveDate,
    label: String,
}

fn open_release(path: &Path) -> Result<Release> {
    let label = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mut reader = open_text(path).map_err(|e| bad_file(&label, e))?;
    let mut line = String::new();
    let mut date = None;
    loop {
        if !next_line(&mut reader, &mut line).map_err(|e| bad_file(&label, e))? {
            return Err(bad_file(&label, "not a VCF: no #CHROM line"));
        }
        if let Some(d) = line.strip_prefix("##fileDate=") {
            date = parse_date(d);
        }
        if line.starts_with("#CHROM") {
            break;
        }
        if !line.starts_with('#') {
            return Err(bad_file(&label, "not a VCF: a data line before #CHROM"));
        }
    }
    let date = date.ok_or_else(|| bad_file(&label, "no ##fileDate, so the ClinVar release is unknown"))?;
    Ok(Release { reader, date, label })
}

/// The release date (`##fileDate`) of a ClinVar VCF.
pub fn release_date(path: &Path) -> Result<NaiveDate> {
    Ok(open_release(path)?.date)
}

fn info<'a>(info: &'a str, key: &str) -> Option<&'a str> {
    info.split(';').find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

/// A ClinVar record the person carries.
#[derive(Debug, Clone, PartialEq)]
pub struct Carried {
    pub key: Key,
    pub chrom: String,
    pub reference: String,
    pub alt: String,
    pub variation_id: i64,
    pub gene: Option<String>,
    pub significance: String,
    pub stars: i16,
}

/// The person's alt alleles in sorted order: (key, trimmed REF, trimmed ALT).
pub trait Alleles: Send {
    fn next_allele(&mut self) -> Result<Option<(Key, String, String)>>;
}

/// Alt sites a facts file cites, for a dataset without a calls VCF.
pub struct FactAlleles(std::vec::IntoIter<(Key, String, String)>);

impl FactAlleles {
    pub fn new(mut sites: Vec<(Key, String, String)>) -> FactAlleles {
        sites.sort();
        sites.dedup();
        FactAlleles(sites.into_iter())
    }
}

impl Alleles for FactAlleles {
    fn next_allele(&mut self) -> Result<Option<(Key, String, String)>> {
        Ok(self.0.next())
    }
}

/// The alt alleles in a calls VCF's first sample genotype.
pub struct VcfAlleles {
    reader: Box<dyn BufRead + Send>,
    line: String,
    queue: std::collections::VecDeque<(Key, String, String)>,
    last: Key,
    label: String,
}

impl VcfAlleles {
    pub fn open(path: &Path, label: &str) -> Result<VcfAlleles> {
        VcfAlleles::from_reader(File::open(path).map_err(|e| bad_file(label, e))?, label)
    }

    /// The calls VCF read front to back from `r`, such as a stored blob (gzipped or plain).
    pub fn from_reader(r: impl Read + Send + 'static, label: &str) -> Result<VcfAlleles> {
        Ok(VcfAlleles {
            reader: text_reader(r).map_err(|e| bad_file(label, e))?,
            line: String::new(),
            queue: Default::default(),
            last: (0, 0),
            label: label.into(),
        })
    }
}

impl Alleles for VcfAlleles {
    fn next_allele(&mut self) -> Result<Option<(Key, String, String)>> {
        while self.queue.is_empty() {
            if !next_line(&mut self.reader, &mut self.line).map_err(|e| bad_file(&self.label, e))? {
                return Ok(None);
            }
            if self.line.starts_with('#') || self.line.trim().is_empty() {
                continue;
            }
            let Some(rec) = Record::parse(&self.line) else {
                return Err(bad_file(&self.label, "a line that is not a VCF record"));
            };
            let Some(rank) = contig_rank(&rec.chrom) else {
                continue;
            };
            let key = (rank, rec.pos);
            if key < self.last {
                return Err(bad_file(
                    &self.label,
                    "records are not sorted by GRCh38 contig order (chr1 to chr22, X, Y, M)",
                ));
            }
            self.last = key;
            let (gt, _) = rec.genotype();
            let mut carried: Vec<usize> = gt.into_iter().flatten().filter(|a| *a > 0).collect();
            carried.sort_unstable();
            carried.dedup();
            for a in carried {
                if let Some(alt) = rec.alts.get(a - 1).filter(|x| !x.starts_with(['<', '*', '.'])) {
                    let (r, x) = trim_alleles(&rec.reference, alt);
                    self.queue.push_back((key, r, x));
                }
            }
        }
        Ok(self.queue.pop_front())
    }
}

/// A person's alleles that remember whether reading them failed, so a broken calls VCF is told apart
/// from a broken release.
struct Watched {
    inner: Box<dyn Alleles>,
    failed: bool,
}

impl Alleles for Watched {
    fn next_allele(&mut self) -> Result<Option<(Key, String, String)>> {
        let next = self.inner.next_allele();
        self.failed |= next.is_err();
        next
    }
}

/// Merge-join a ClinVar release with one person's alleles, both sorted by position. Returns the
/// release date and the records whose exact allele the person carries. Stops reading the release once
/// the person's alleles run out.
pub fn carried_records(release: &Path, person: &mut dyn Alleles) -> Result<(NaiveDate, Vec<Carried>)> {
    let Release {
        mut reader,
        date,
        label,
    } = open_release(release)?;
    let mut out = Vec::new();
    let mut pending = person.next_allele()?;
    let mut group: Vec<(String, String)> = Vec::new();
    let mut group_key: Option<Key> = None;
    let mut fill = |pending: &mut Option<(Key, String, String)>,
                    group: &mut Vec<(String, String)>,
                    group_key: &mut Option<Key>|
     -> Result<()> {
        group.clear();
        *group_key = pending.as_ref().map(|p| p.0);
        while let Some((k, r, a)) = pending.take() {
            if Some(k) != *group_key {
                *pending = Some((k, r, a));
                break;
            }
            group.push((r, a));
            *pending = person.next_allele()?;
        }
        Ok(())
    };
    fill(&mut pending, &mut group, &mut group_key)?;
    let mut line = String::new();
    let mut last: Key = (0, 0);
    while let Some(gk) = group_key {
        if !next_line(&mut reader, &mut line).map_err(|e| bad_file(&label, e))? {
            break;
        }
        let mut cols = line.trim_end_matches(['\n', '\r']).splitn(9, '\t');
        let Some(chrom) = cols.next() else {
            continue;
        };
        let Some(rank) = contig_rank(chrom) else {
            continue;
        };
        let Some(pos) = cols.next() else {
            return Err(bad_file(&label, "a record with fewer than the 8 VCF columns"));
        };
        let pos: i64 = pos
            .parse()
            .map_err(|_| bad_file(&label, format!("a POS that is not a number: {pos}")))?;
        let key = (rank, pos);
        if key < last {
            return Err(bad_file(&label, "records are not sorted by GRCh38 contig order"));
        }
        last = key;
        // Every record needs its eight columns, carried or not, so the full pass over a release
        // refuses one with a cut row instead of letting a later run skip the record unseen.
        let (Some(id), Some(reference), Some(alt), Some(_qual), Some(_filter), Some(info_col)) = (
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
        ) else {
            return Err(bad_file(&label, "a record with fewer than the 8 VCF columns"));
        };
        let mut gk = gk;
        while gk < key {
            fill(&mut pending, &mut group, &mut group_key)?;
            match group_key {
                Some(k) => gk = k,
                None => break,
            }
        }
        if group_key != Some(key) {
            continue;
        }
        let (Ok(variation_id), Some(sig)) = (id.parse::<i64>(), info(info_col, "CLNSIG")) else {
            continue;
        };
        if group.contains(&trim_alleles(reference, alt)) {
            out.push(Carried {
                key,
                chrom: chrom.to_string(),
                reference: reference.to_string(),
                alt: alt.to_string(),
                variation_id,
                gene: info(info_col, "GENEINFO")
                    .and_then(|g| g.split(['|', ':']).next())
                    .filter(|g| !g.is_empty())
                    .map(str::to_string),
                significance: sig.to_string(),
                stars: stars_of(info(info_col, "CLNREVSTAT").unwrap_or_default()),
            });
        }
    }
    // The release ended first: read the person's remaining calls too, so a calls file out of order
    // past the release's last record is refused rather than read only in part.
    while pending.is_some() {
        pending = person.next_allele()?;
    }
    Ok((date, out))
}

// ----------------------------------------------------------- database ----

/// A variant a current fact cites, with what the fact says about it.
#[derive(Debug, Clone)]
struct FactSite {
    chrom: String,
    key: Key,
    alleles: (String, String),
    variation_id: Option<i64>,
    fact_id: String,
    plp: bool,
    stars: Option<i16>,
    hidden: bool,
    alt_called: bool,
    sensitive: bool,
    adult_onset: bool,
    carrier: bool,
    /// The person withdrew the finding (`withdrawal.rs`).
    withdrawn: bool,
}

impl FactSite {
    /// Whether the minor rule keeps the finding back while the person is a minor.
    fn kept_back(&self) -> bool {
        self.sensitive || self.adult_onset || self.carrier
    }
}

/// The findings that decide the change of a ClinVar record all of `named` cite. For a minor these are the ones
/// that show, when there is one (#576): a finding that is kept back must neither stop their change nor cause one.
/// `own`: the record is there without the findings kept back. If it is not, or only they cite it, they decide, and
/// its event is kept back too.
fn deciding(named: Vec<&FactSite>, minor: bool, own: bool) -> Vec<&FactSite> {
    if !minor {
        return named;
    }
    let (kept_back, shown): (Vec<_>, Vec<_>) = named.into_iter().partition(|s| s.kept_back());
    if own && !shown.is_empty() { shown } else { kept_back }
}

/// (fact id, category, sensitive, adult onset, carrier, fact, withdrawn) of one finding row.
type FactSiteRow = (String, String, bool, bool, bool, sqlx::types::Json<Value>, bool);

/// The dataset's finding sites, withdrawn ones included and marked: a withdrawn finding still supplies
/// its carried allele to a facts-only comparison, so the dataset's baseline stays whole while the
/// finding is withdrawn and a restore does not read as a ClinVar change. The comparison holds back the
/// events of a record only withdrawn findings name.
async fn fact_sites(conn: &mut PgConnection, dataset_id: Uuid) -> Result<Vec<FactSite>> {
    let on_file = crate::withdrawal::on_file(&mut *conn).await?;
    let sql = format!(
        "select f.fact_id, f.category, f.sensitive, f.adult_onset, f.carrier, f.fact, {} from genome_finding f \
         where f.dataset_id = $1 and f.status in ('current', 'superseded') order by f.fact_id",
        crate::withdrawal::withdrawn_sql("f", "null", on_file)
    );
    let rows: Vec<FactSiteRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(dataset_id)
        .fetch_all(conn)
        .await?;
    let mut out = Vec::new();
    for (fact_id, category, sensitive, adult_onset, carrier, fact, withdrawn) in rows {
        let fact = fact.0;
        let stars = fact
            .pointer("/evidence/clinvar_stars")
            .and_then(Value::as_i64)
            .and_then(|s| i16::try_from(s).ok());
        for v in fact.get("variants").and_then(Value::as_array).into_iter().flatten() {
            let (Some(chrom), Some(pos)) = (
                v.get("chrom").and_then(Value::as_str),
                v.get("pos").and_then(Value::as_i64),
            ) else {
                continue;
            };
            let Some(rank) = contig_rank(chrom) else {
                continue;
            };
            let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default();
            out.push(FactSite {
                chrom: chrom.to_string(),
                key: (rank, pos),
                alleles: trim_alleles(s("ref"), s("alt")),
                variation_id: v.get("clinvar_variation_id").and_then(Value::as_i64),
                fact_id: fact_id.clone(),
                plp: PLP_CATEGORIES.contains(&category.as_str()),
                stars,
                hidden: fact.get("hidden_by_default").and_then(Value::as_bool).unwrap_or(false),
                alt_called: v.pointer("/genotype/call_state").and_then(Value::as_str) == Some("alt"),
                sensitive,
                adult_onset,
                carrier,
                withdrawn,
            });
        }
    }
    Ok(out)
}

/// Per-dataset ClinVar comparison status for one retained genome dataset (current or superseded,
/// excluding retracted datasets).
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct DatasetComparison {
    pub id: Uuid,
    pub assay: String,
    pub imported_at: DateTime<Utc>,
    pub lifecycle: String,
    pub facts_release: Option<String>,
    pub last_compared_release: Option<NaiveDate>,
    pub state: String,
    pub basis: Option<String>,
    pub src: String,
}

/// Every retained genome dataset of `profile_id` with its ClinVar comparison state, newest first.
/// Retracted datasets and datasets whose backing document was retracted are excluded.
pub async fn list_dataset_comparisons(conn: &mut PgConnection, profile_id: Uuid) -> Result<Vec<DatasetComparison>> {
    Ok(sqlx::query_as(
        "select d.id, d.assay, d.imported_at, d.status as lifecycle, \
         nullif(btrim(d.db_versions ->> 'clinvar'), '') as facts_release, \
         d.clinvar_compared as last_compared_release, \
         d.clinvar_state as state, d.clinvar_basis as basis, d.src_id as src \
         from genome_dataset d \
         where d.profile_id = $1 and d.status in ('current', 'superseded') \
         and not exists (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted') \
         order by d.imported_at desc, d.id desc",
    )
    .bind(profile_id)
    .fetch_all(conn)
    .await?)
}

/// One dataset's outcome.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DatasetReport {
    pub dataset_id: Uuid,
    pub profile_id: Uuid,
    /// The profile's slug, so an operator can tell whose genome it is.
    pub profile: String,
    pub assay: String,
    /// Why nothing was compared: `already_compared` (this release or a newer one was compared),
    /// `older_than_genome_file` (the facts were annotated with a newer ClinVar), `unreadable` (the
    /// dataset's calls VCF could not be read in GRCh38 contig order; see `error`), `no_longer_current`
    /// (the dataset was replaced or its genome file retracted while the run went on).
    pub skipped: Option<&'static str>,
    /// What went wrong when `skipped` is `unreadable`: file and dataset ids only, never a genotype.
    pub error: Option<String>,
    pub carried: usize,
    pub events: usize,
    pub alerts: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiffReport {
    pub release: NaiveDate,
    pub datasets: Vec<DatasetReport>,
}

#[derive(sqlx::FromRow)]
struct DatasetRow {
    id: Uuid,
    profile_id: Uuid,
    household_id: Uuid,
    slug: String,
    document_id: Option<Uuid>,
    assay: String,
    db_versions: sqlx::types::Json<Value>,
    vcf: Option<String>,
}

/// Compare every current genome dataset with the ClinVar release at `release` (a GRCh38 VCF), write
/// the events and alerts, and keep the carried records as each dataset's new snapshot. One
/// transaction per dataset. The minor rule counts age with `access::majority` on `access::today`, as
/// every other minor check does.
pub async fn diff_release(pool: &PgPool, blobs: &BlobStore, release: &Path) -> Result<DiffReport> {
    diff_release_in(pool, blobs, release, None).await
}

/// [`diff_release`] for the genomes of one household only (its weekly ClinVar source), or of every
/// household when `household` is None.
pub async fn diff_release_in(
    pool: &PgPool,
    blobs: &BlobStore,
    release: &Path,
    household: Option<Uuid>,
) -> Result<DiffReport> {
    // Read the whole release once first: a release that is truncated, corrupt or out of order stops
    // the run before any dataset is compared, so it is never reported as a broken genome.
    let path = release.to_path_buf();
    let date = blocking(move || {
        let mut past_the_end = FactAlleles::new(vec![((u8::MAX, i64::MAX), String::new(), String::new())]);
        carried_records(&path, &mut past_the_end).map(|(date, _)| date)
    })
    .await?;
    let mut conn = pool.acquire().await?;
    let datasets: Vec<DatasetRow> = sqlx::query_as(
        "select d.id, d.profile_id, p.household_id, p.slug, d.document_id, d.assay, d.db_versions, encode(d.vcf_blob, 'hex') as vcf \
         from genome_dataset d join profile p on p.id = d.profile_id where d.status in ('current', 'superseded') and not exists \
         (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted') \
         and ($1::uuid is null or p.household_id = $1) \
         order by d.status <> 'current', d.assay in ('chip', 'chip_imputed'), d.imported_at, d.id",
    )
    .bind(household)
    .fetch_all(&mut *conn)
    .await?;
    drop(conn);
    let mut reports = Vec::new();
    for ds in datasets {
        reports.push(diff_dataset(pool, blobs, release, date, &ds).await?);
    }
    Ok(DiffReport {
        release: date,
        datasets: reports,
    })
}

async fn diff_dataset(
    pool: &PgPool,
    blobs: &BlobStore,
    release: &Path,
    date: NaiveDate,
    ds: &DatasetRow,
) -> Result<DatasetReport> {
    let mut report = DatasetReport {
        dataset_id: ds.id,
        profile_id: ds.profile_id,
        profile: ds.slug.clone(),
        assay: ds.assay.clone(),
        skipped: None,
        error: None,
        carried: 0,
        events: 0,
        alerts: 0,
    };
    let mut tx = pool.begin().await?;
    let locked =
        ownhealth_core::review_locks::lock_clinvar_dataset(&mut tx, ds.id, ds.profile_id, ds.document_id).await?;
    let Some((status, build, prev_date)) = locked else {
        report.skipped = Some("no_longer_current");
        return Ok(report);
    };
    let is_current = status == "current";
    let is_retained = is_current || status == "superseded";
    if !is_retained {
        report.skipped = Some("no_longer_current");
        return Ok(report);
    }
    if build != "GRCh38" {
        sqlx::query(
            "update genome_dataset set clinvar_state = 'unsupported', clinvar_basis = null, \
             clinvar_checked_release = greatest(coalesce(clinvar_checked_release, $2), $2), \
             clinvar_error = null where id = $1",
        )
        .bind(ds.id)
        .bind(date)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        report.skipped = Some("unsupported");
        return Ok(report);
    }
    let facts_release = ds
        .db_versions
        .0
        .get("clinvar")
        .and_then(Value::as_str)
        .map(str::to_string);
    if prev_date.is_some_and(|p| p >= date) {
        report.skipped = Some("already_compared");
        return Ok(report);
    }
    if prev_date.is_none() && facts_release.as_deref().and_then(parse_date).is_some_and(|f| f > date) {
        sqlx::query(
            "update genome_dataset set clinvar_checked_release = greatest(coalesce(clinvar_checked_release, $2), $2) \
             where id = $1",
        )
        .bind(ds.id)
        .bind(date)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        report.skipped = Some("older_than_genome_file");
        return Ok(report);
    }
    let basis = if ds.vcf.is_some() { "vcf" } else { "facts_only" };
    let profile = get_profile(&mut tx, ds.profile_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("profile {}", ds.profile_id)))?;
    let aom = majority(&mut tx, ds.household_id).await?;
    let minor = profile.is_minor(today(), aom);
    let sites = fact_sites(&mut tx, ds.id).await?;
    // Whether the person has these alleles whatever a finding kept back says: with no calls VCF, the alleles come
    // from the findings alone.
    let own_alleles = |key: Key, alleles: &(String, String)| {
        let mut here = sites
            .iter()
            .filter(|s| s.alt_called && s.key == key && s.alleles == *alleles)
            .peekable();
        !minor || ds.vcf.is_some() || here.peek().is_none() || here.any(|s| !s.kept_back())
    };
    let own_baseline = |b: &&BaselineRow| {
        !(minor && b.kept_back)
            && b.site.as_ref().is_none_or(|(chrom, pos, r, a)| {
                contig_rank(chrom).is_none_or(|rank| own_alleles((rank, *pos), &trim_alleles(r, a)))
            })
    };
    let label = format!("the calls VCF of dataset {}", ds.id);
    let (store, vcf, owner) = (blobs.clone(), ds.vcf.clone(), BlobOwner::Profile(ds.profile_id));
    let fact_alleles: Vec<(Key, String, String)> = sites
        .iter()
        .filter(|s| s.alt_called)
        .map(|s| (s.key, s.alleles.0.clone(), s.alleles.1.clone()))
        .collect();
    let rel = release.to_path_buf();
    // The outer error is the release's and stops the run; the inner one is this dataset's calls VCF,
    // which must not stop the other datasets.
    let read = blocking(move || -> Result<Result<Vec<Carried>>> {
        // read in place, front to back: a sealed VCF is decrypted as it is read, never copied to disk.
        // Opened here, off the runtime: a plain VCF of an older install is hashed once when it opens.
        let vcf_calls: Result<Option<BlobReader>> = vcf
            .as_ref()
            .map(|sha| store.open_seek(owner, sha).map_err(|e| bad_file(&label, e)))
            .transpose();
        let calls = match vcf_calls {
            Ok(c) => c,
            Err(e) => return Ok(Err(e)),
        };
        let person: Box<dyn Alleles> = match calls.map(|r| VcfAlleles::from_reader(r, &label)).transpose() {
            Ok(Some(v)) => Box::new(v),
            Ok(None) => Box::new(FactAlleles::new(fact_alleles)),
            Err(e) => return Ok(Err(e)),
        };
        let mut person = Watched {
            inner: person,
            failed: false,
        };
        match carried_records(&rel, &mut person) {
            Ok((seen, carried)) if seen == date => Ok(Ok(carried)),
            // A local release replaced while the run read it: stop rather than file the new
            // release's records under the old date.
            Ok((seen, _)) => Err(bad_file(
                &rel.file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                format!("the release changed during the run ({seen} instead of {date})"),
            )),
            Err(e) if person.failed => Ok(Err(e)),
            Err(e) => Err(e),
        }
    })
    .await?;
    let mut carried = match read {
        Ok(carried) => carried,
        // Retain any earlier successful clinvar_compared release and carried snapshot, but record
        // that this dataset failed against this release so the status is visible and backfill does
        // not loop on the same release.
        Err(e) => {
            let msg = e.to_string();
            sqlx::query(
                "update genome_dataset set clinvar_state = 'failed', clinvar_basis = $2, \
                 clinvar_checked_release = greatest(coalesce(clinvar_checked_release, $3), $3), \
                 clinvar_error = left($4, 500) where id = $1",
            )
            .bind(ds.id)
            .bind(basis)
            .bind(date)
            .bind(&msg)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            report.skipped = Some("unreadable");
            report.error = Some(msg);
            return Ok(report);
        }
    };
    report.carried = carried.len();
    // One record can stand at two variants of a release, and only the first counts. The one of a finding that shows
    // comes before one that only a finding kept back from a minor brings in.
    carried.sort_by_key(|c| !own_alleles(c.key, &trim_alleles(&c.reference, &c.alt)));

    type CarriedRow = (
        i64,
        String,
        i16,
        NaiveDate,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    );
    let prev_carried: HashMap<i64, BaselineRow> = sqlx::query_as::<_, CarriedRow>(
        "select variation_id, significance, stars, release_date, chrom, pos, ref_allele, alt_allele \
         from clinvar_carried where dataset_id = $1",
    )
    .bind(ds.id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(
        |(v, significance, stars, release_date, chrom, pos, ref_allele, alt_allele)| {
            let site = match (chrom, pos, ref_allele, alt_allele) {
                (Some(c), Some(p), Some(r), Some(a)) => Some((c, p, r, a)),
                _ => None,
            };
            (
                v,
                BaselineRow {
                    significance,
                    stars,
                    release_date: Some(release_date),
                    site,
                    kept_back: false,
                },
            )
        },
    )
    .collect();

    type FrozenRow = (
        i64,
        String,
        i16,
        Option<NaiveDate>,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    );
    let prev_frozen: HashMap<i64, BaselineRow> = sqlx::query_as::<_, FrozenRow>(
        "select variation_id, significance, stars, release_date, chrom, pos, ref_allele, alt_allele \
         from clinvar_withdrawn_baseline where dataset_id = $1",
    )
    .bind(ds.id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(
        |(v, significance, stars, release_date, chrom, pos, ref_allele, alt_allele)| {
            let kept_back = chrom.as_deref() == Some(KEPT_BACK_PLACE);
            let site = match (chrom, pos, ref_allele, alt_allele) {
                (Some(c), Some(p), Some(r), Some(a)) => Some((c, p, r, a)),
                _ => None,
            };
            (
                v,
                BaselineRow {
                    significance,
                    stars,
                    release_date,
                    site,
                    kept_back,
                },
            )
        },
    )
    .collect();

    let first_run = prev_date.is_none();
    let release_from = match prev_date {
        Some(d) => Some(d.to_string()),
        None => facts_release.clone(),
    };
    let release_to = date.to_string();
    let unconfirmed = matches!(ds.assay.as_str(), "chip" | "chip_imputed");

    let mut seen = HashSet::new();
    // Each carried record in this release: the dataset's current ClinVar classification.
    let mut snapshot: Vec<SnapshotRow> = Vec::new();
    // Frozen comparison baselines for records named only by withdrawn findings.
    let mut next_frozen: HashMap<i64, BaselineRow> = HashMap::new();
    // Records that only a finding kept back from a minor brings in: for the findings that show, this release omits
    // them. A baseline of theirs is kept as for an omitted record, and takes the place of the other one.
    let mut omitted: HashSet<i64> = HashSet::new();
    // Those of them that were compared: the change of the finding kept back is on file, so its baseline is used up.
    let mut spent: HashSet<i64> = HashSet::new();
    for c in &carried {
        if !seen.insert(c.variation_id) {
            continue;
        }
        let alleles = trim_alleles(&c.reference, &c.alt);
        let site = (c.chrom.clone(), c.key.1, alleles.0.clone(), alleles.1.clone());
        // Always record this release's actual classification in `clinvar_carried`.
        snapshot.push(SnapshotRow {
            variation_id: c.variation_id,
            gene: c.gene.clone(),
            significance: c.significance.clone(),
            stars: c.stars,
            chrom: site.0.clone(),
            pos: site.1,
            ref_allele: site.2.clone(),
            alt_allele: site.3.clone(),
        });
        let named = sites
            .iter()
            .filter(|s| s.variation_id == Some(c.variation_id) || (s.key == c.key && s.alleles == alleles))
            .collect();
        let own = own_alleles(c.key, &alleles);
        if !own {
            omitted.insert(c.variation_id);
        }
        let named = deciding(named, minor, own);
        // The comparison baseline before this release: a frozen pre-withdrawal baseline takes
        // precedence over the previous release's carried classification. One that only a finding kept
        // back brought in is no baseline for the others.
        let frozen = prev_frozen.get(&c.variation_id).filter(|b| !own || own_baseline(b));
        let carried_before = prev_carried.get(&c.variation_id).filter(|b| !own || own_baseline(b));
        let baseline = frozen.or(carried_before);
        // A record only withdrawn findings name makes no event while they are withdrawn, and its
        // frozen comparison baseline stays separate from `clinvar_carried`: after a restore,
        // `clinvar_now` describes this release, while the next comparison still diffs against what
        // was known before withdrawal.
        if !named.is_empty() && named.iter().all(|s| s.withdrawn) {
            let frozen_row = match baseline {
                // the place says whose baseline it is, so one of a finding kept back never takes that of another
                Some(b) => BaselineRow {
                    site: b.site.clone().filter(|_| own).or(Some(site)),
                    kept_back: false,
                    ..b.clone()
                },
                None if first_run => BaselineRow {
                    significance: FACTS_BASELINE.into(),
                    stars: 0,
                    release_date: None,
                    site: Some(site),
                    kept_back: false,
                },
                None => BaselineRow {
                    significance: ABSENT_BASELINE.into(),
                    stars: 0,
                    release_date: prev_date,
                    site: Some(site),
                    kept_back: false,
                },
            };
            next_frozen.insert(c.variation_id, frozen_row);
            continue;
        }
        if !own {
            spent.insert(c.variation_id);
        }
        // A record whose baseline is still the genome file is compared as on a first comparison.
        let from_facts = baseline.is_some_and(|b| b.significance == FACTS_BASELINE);
        let was_absent = baseline.is_some_and(|b| b.significance == ABSENT_BASELINE);
        let first_run = first_run || from_facts;
        let prev_class = baseline.filter(|_| !from_facts && !was_absent);
        let effective_from = if from_facts {
            facts_release.clone()
        } else if let Some(b) = frozen {
            b.release_date.map(|d| d.to_string()).or_else(|| release_from.clone())
        } else {
            release_from.clone()
        };
        let release_from = &effective_from;
        let mut matches: Vec<&FactSite> = named.into_iter().filter(|s| !s.withdrawn).collect();
        matches.sort_by_key(|s| !s.plp);
        let fact = matches.first().copied();
        let old: Option<Before> = if first_run {
            fact.filter(|f| f.plp).map(|f| Before {
                class: "plp",
                stars: f.stars,
            })
        } else {
            prev_class.map(|b| Before {
                class: class_of(&b.significance),
                stars: Some(b.stars),
            })
        };
        let new_class = class_of(&c.significance);
        // A move inside one class (Pathogenic to Likely_pathogenic, same stars) is still a change.
        let moved = !first_run && prev_class.is_some_and(|b| !same_significance(&b.significance, &c.significance));
        let Some(kind) =
            event_kind(old.as_ref(), new_class, c.stars, first_run).or(moved.then_some("significance_changed"))
        else {
            continue;
        };
        let gene = c.gene.as_deref();
        let sensitive = fact.is_some_and(|f| f.sensitive)
            || is_sensitive_gene(gene)
            || sensitive_gene_at(&c.chrom, c.key.1).is_some();
        let adult_onset = fact.is_some_and(|f| f.adult_onset);
        let carrier = match fact {
            Some(f) => f.carrier,
            None => !carrier_spans_overlapping(&c.chrom, c.key.1, c.key.1).is_empty(),
        };
        let minor_gated = minor && (sensitive || adult_onset || carrier);
        let shown_plp = match fact {
            Some(f) if f.plp => !f.hidden && !minor_gated,
            _ => old.as_ref().and_then(|o| o.stars).unwrap_or(0) >= ALERT_MIN_STARS && !minor_gated,
        };
        let alerted = is_current && alerts(kind, old.as_ref(), c.stars, is_sf_gene(gene), shown_plp);
        let old_json = match &old {
            None if first_run => json!({}),
            None => json!({"in_previous_release": false}),
            Some(o) => {
                let mut m = json!({"class": o.class, "stars": o.stars});
                if !first_run && let Some(b) = prev_class {
                    m["significance"] = json!(b.significance);
                }
                if let Some(f) = fact {
                    m["fact_id"] = json!(f.fact_id);
                }
                m
            }
        };
        let new_json = json!({"class": new_class, "significance": c.significance, "stars": c.stars});
        let event_id: Uuid = sqlx::query_scalar(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted, fact_id, chrom, pos, ref_allele, alt_allele) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18) returning id",
        )
        .bind(ds.profile_id)
        .bind(ds.id)
        .bind(c.variation_id)
        .bind(kind)
        .bind(gene)
        .bind(sensitive)
        .bind(adult_onset)
        .bind(carrier)
        .bind(&old_json)
        .bind(&new_json)
        .bind(release_from)
        .bind(&release_to)
        .bind(alerted)
        .bind(fact.map(|f| f.fact_id.as_str()))
        .bind(&site.0)
        .bind(site.1)
        .bind(&site.2)
        .bind(&site.3)
        .fetch_one(&mut *tx)
        .await?;
        report.events += 1;
        if !alerted {
            continue;
        }
        let withheld = minor_gated || (sensitive && !profile.genome_sensitive_ui);
        // Nothing that names the variant or the way its class moved goes into the item: a reviewer
        // may lack read:genome or read:sensitive, and the subject's switch may change later. The kind
        // stays on genome_event, read through the gated events route by event_id.
        let mut payload = json!({
            "event_id": event_id,
            "withheld": withheld,
            "unconfirmed": unconfirmed,
            "release_from": release_from,
            "release_to": release_to,
        });
        with_summaries(&mut payload, withheld, unconfirmed);
        // The same change seen through another dataset of this profile already has its item, open or
        // already decided: a dismissed alert is not raised again. An item whose genome file was
        // retracted no longer stands for the change. Datasets run non-chip first within one run; an
        // open chip item found by a later genome file becomes the confirmed item.
        let earlier =
            ownhealth_core::review_locks::lock_prior_clinvar_items(&mut tx, ds.profile_id, c.variation_id, &release_to)
                .await?;
        if !earlier.is_empty() {
            let chip_only = earlier.iter().all(|(_, _, chip)| *chip);
            if let Some((item, _, _)) = earlier.iter().find(|(_, open, _)| *open)
                && chip_only
                && !unconfirmed
            {
                sqlx::query("update review_item set ref_id = $2, document_id = $3, payload = $4 where id = $1")
                    .bind(item)
                    .bind(event_id)
                    .bind(ds.document_id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            continue;
        }
        report.alerts += 1;
        create_item(
            &mut tx,
            &ReviewItemIn {
                kind: ALERT_KIND.into(),
                household_id: Some(ds.household_id),
                profile_id: Some(ds.profile_id),
                payload,
                reasons: vec!["clinvar_change".into()],
                ref_table: Some("genome_event".into()),
                ref_id: Some(event_id),
                document_id: ds.document_id,
                ..ReviewItemIn::default()
            },
        )
        .await?;
    }
    // Retain pending frozen baselines whenever this release omits the record, whether the finding
    // is still withdrawn or has since been restored: the baseline is consumed only when the record
    // returns in `carried` and is compared.
    for (vid, baseline) in &prev_frozen {
        if !seen.contains(vid) || (omitted.contains(vid) && own_baseline(&baseline)) {
            next_frozen.insert(*vid, baseline.clone());
            omitted.remove(vid);
        } else if minor && !own_baseline(&baseline) && !spent.contains(vid) {
            // no finding that shows was compared with it, so it waits until the person is of age
            next_frozen.entry(*vid).or_insert_with(|| baseline.clone());
        }
    }
    // Retain carried baselines for exclusively-withdrawn records even when this release omits them,
    // so restoration does not lose the pre-withdrawal comparison baseline. Legacy pre-1899 carried
    // rows have no stored site; when the dataset has a withdrawn allele-only finding and no finding
    // explicitly names the variation by id, conservatively retain the siteless baseline so omission
    // behaves as if the release had not happened. Active findings keep normal removal otherwise.
    let by_allele_only: Vec<&FactSite> = sites.iter().filter(|s| s.variation_id.is_none()).collect();
    let shown_by_allele_only = minor && by_allele_only.iter().any(|s| !s.kept_back());
    let any_withdrawn_allele_only = by_allele_only.iter().any(|s| s.withdrawn);
    let has_withdrawn_allele_only = deciding(by_allele_only, minor, true).iter().any(|s| s.withdrawn);
    for (vid, baseline) in &prev_carried {
        let takes_place = omitted.contains(vid) && own_baseline(&baseline);
        // An older baseline stays, but one of a finding kept back gives way to that of a finding that shows.
        let stays = |b: &BaselineRow| own_baseline(&b) || !own_baseline(&baseline);
        if !takes_place && (seen.contains(vid) || next_frozen.get(vid).is_some_and(stays)) {
            continue;
        }
        let site_key = baseline
            .site
            .as_ref()
            .and_then(|(chrom, pos, r, a)| contig_rank(chrom).map(|rank| ((rank, *pos), trim_alleles(r, a))));
        let named = sites
            .iter()
            .filter(|s| {
                s.variation_id == Some(*vid)
                    || site_key
                        .as_ref()
                        .is_some_and(|(key, alleles)| s.key == *key && s.alleles == *alleles)
            })
            // A row with no site can also be the record of a finding that shows and is known by its alleles alone.
            .filter(|s| baseline.site.is_some() || !shown_by_allele_only || !s.kept_back())
            .collect();
        let named = deciding(named, minor, own_baseline(&baseline));
        if (!named.is_empty() && named.iter().all(|s| s.withdrawn))
            || (baseline.site.is_none() && named.is_empty() && has_withdrawn_allele_only)
        {
            next_frozen.insert(*vid, baseline.clone());
        } else if shown_by_allele_only && baseline.site.is_none() && !next_frozen.contains_key(vid) {
            // What an adult's comparison keeps. It is marked, so nothing that shows to the minor's guardians uses it,
            // and a change is told after the person comes of age.
            let mut named = sites.iter().filter(|s| s.variation_id == Some(*vid)).peekable();
            if (named.peek().is_none() && any_withdrawn_allele_only)
                || (named.peek().is_some() && named.all(|s| s.withdrawn))
            {
                next_frozen.insert(
                    *vid,
                    BaselineRow {
                        kept_back: true,
                        ..baseline.clone()
                    },
                );
            }
        }
    }
    // On a dataset's first comparison, an exclusively-withdrawn finding whose VariationID is
    // omitted from this release still keeps its imported facts baseline in `next_frozen` (never in
    // `clinvar_carried`) so a later comparison after restore diffs against the imported class and
    // stars rather than treating the record as new.
    if first_run {
        for s in &sites {
            let Some(vid) = s.variation_id else {
                continue;
            };
            if !omitted.contains(&vid) && (seen.contains(&vid) || next_frozen.contains_key(&vid)) {
                continue;
            }
            let named = sites
                .iter()
                .filter(|o| o.variation_id == Some(vid) || (o.key == s.key && o.alleles == s.alleles))
                .collect();
            let named = deciding(named, minor, true);
            if named.iter().any(|o| std::ptr::eq(*o, s)) && named.iter().all(|o| o.withdrawn) {
                next_frozen.insert(
                    vid,
                    BaselineRow {
                        significance: FACTS_BASELINE.into(),
                        stars: 0,
                        release_date: None,
                        site: Some((s.chrom.clone(), s.key.1, s.alleles.0.clone(), s.alleles.1.clone())),
                        kept_back: false,
                    },
                );
            }
        }
    }
    sqlx::query("delete from clinvar_carried where dataset_id = $1")
        .bind(ds.id)
        .execute(&mut *tx)
        .await?;
    let ids: Vec<i64> = snapshot.iter().map(|s| s.variation_id).collect();
    let genes: Vec<Option<String>> = snapshot.iter().map(|s| s.gene.clone()).collect();
    let sigs: Vec<String> = snapshot.iter().map(|s| s.significance.clone()).collect();
    let stars: Vec<i16> = snapshot.iter().map(|s| s.stars).collect();
    let chroms: Vec<String> = snapshot.iter().map(|s| s.chrom.clone()).collect();
    let positions: Vec<i64> = snapshot.iter().map(|s| s.pos).collect();
    let refs: Vec<String> = snapshot.iter().map(|s| s.ref_allele.clone()).collect();
    let alts: Vec<String> = snapshot.iter().map(|s| s.alt_allele.clone()).collect();
    sqlx::query(
        "insert into clinvar_carried \
         (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, ref_allele, alt_allele) \
         select $1, $2, * from unnest($3::bigint[], $4::text[], $5::text[], $6::smallint[], \
         $7::text[], $8::bigint[], $9::text[], $10::text[])",
    )
    .bind(ds.id)
    .bind(date)
    .bind(&ids)
    .bind(&genes)
    .bind(&sigs)
    .bind(&stars)
    .bind(&chroms)
    .bind(&positions)
    .bind(&refs)
    .bind(&alts)
    .execute(&mut *tx)
    .await?;
    // An event from before migration 1902 gets its site while a release still has its record: the next
    // release may drop the record, and the snapshot with it.
    sqlx::query(
        "update genome_event e set chrom = c.chrom, pos = c.pos, ref_allele = c.ref_allele, \
         alt_allele = c.alt_allele from clinvar_carried c \
         where e.dataset_id = $1 and c.dataset_id = $1 and c.variation_id = e.variation_id and e.pos is null",
    )
    .bind(ds.id)
    .execute(&mut *tx)
    .await?;

    sqlx::query("delete from clinvar_withdrawn_baseline where dataset_id = $1")
        .bind(ds.id)
        .execute(&mut *tx)
        .await?;
    if !next_frozen.is_empty() {
        let mut f_ids = Vec::with_capacity(next_frozen.len());
        let mut f_sigs = Vec::with_capacity(next_frozen.len());
        let mut f_stars = Vec::with_capacity(next_frozen.len());
        let mut f_dates = Vec::with_capacity(next_frozen.len());
        let mut f_chroms = Vec::with_capacity(next_frozen.len());
        let mut f_positions = Vec::with_capacity(next_frozen.len());
        let mut f_refs = Vec::with_capacity(next_frozen.len());
        let mut f_alts = Vec::with_capacity(next_frozen.len());
        for (vid, row) in next_frozen {
            f_ids.push(vid);
            f_sigs.push(row.significance);
            f_stars.push(row.stars);
            f_dates.push(row.release_date);
            match row.site {
                Some((c, p, r, a)) => {
                    f_chroms.push(Some(c));
                    f_positions.push(Some(p));
                    f_refs.push(Some(r));
                    f_alts.push(Some(a));
                }
                None => {
                    f_chroms.push(row.kept_back.then(|| KEPT_BACK_PLACE.to_string()));
                    f_positions.push(None);
                    f_refs.push(None);
                    f_alts.push(None);
                }
            }
        }
        sqlx::query(
            "insert into clinvar_withdrawn_baseline \
             (dataset_id, variation_id, significance, stars, release_date, chrom, pos, ref_allele, alt_allele) \
             select $1, * from unnest($2::bigint[], $3::text[], $4::smallint[], $5::date[], \
             $6::text[], $7::bigint[], $8::text[], $9::text[])",
        )
        .bind(ds.id)
        .bind(&f_ids)
        .bind(&f_sigs)
        .bind(&f_stars)
        .bind(&f_dates)
        .bind(&f_chroms)
        .bind(&f_positions)
        .bind(&f_refs)
        .bind(&f_alts)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "update genome_dataset set clinvar_compared = $2, clinvar_state = 'compared', clinvar_basis = $3, \
         clinvar_checked_release = greatest(coalesce(clinvar_checked_release, $2), $2), \
         clinvar_error = null where id = $1",
    )
    .bind(ds.id)
    .bind(date)
    .bind(basis)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(report)
}

/// The open alerts of events that became sensitive after they were raised say what a new one would: a withheld
/// result changed, unless the person shows sensitive results. `minors_only`: the events tell a carrier state,
/// which is withheld from a child's guardians alone.
pub(crate) async fn withhold_alerts(conn: &mut PgConnection, events: &[Uuid], minors_only: bool) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let items: Vec<(Uuid, Uuid, Uuid, bool)> = sqlx::query_as(
        "select id, profile_id, ref_id, coalesce((payload ->> 'unconfirmed')::boolean, false) from review_item \
         where kind = 'genome_reinterpretation' and status = 'open' and ref_table = 'genome_event' and ref_id = any($1) and profile_id is not null order by id",
    )
    .bind(events)
    .fetch_all(&mut *conn)
    .await?;
    for (item, profile_id, event, unconfirmed) in items {
        let Some(profile) = get_profile(&mut *conn, profile_id).await? else {
            continue;
        };
        let aom = majority(&mut *conn, profile.household_id).await?;
        if (minors_only || profile.genome_sensitive_ui) && !profile.is_minor(today(), aom) {
            continue;
        }
        // only the words change, and only while the item is still about this event
        let mut words = json!({"withheld": true});
        with_summaries(&mut words, true, unconfirmed);
        sqlx::query("update review_item set payload = payload || $3 where id = $1 and ref_id = $2 and status = 'open'")
            .bind(item)
            .bind(event)
            .bind(&words)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Whether the minor rule applies to the person today.
pub async fn is_minor_now(conn: &mut PgConnection, profile: &Profile) -> Result<bool> {
    Ok(profile.is_minor(today(), majority(&mut *conn, profile.household_id).await?))
}

/// The ids among `findings` that the minor rule does not keep back, in their order.
pub async fn shown_to_a_minor(conn: &mut PgConnection, findings: &[Uuid]) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select id from genome_finding where id = any($1) and not (sensitive or adult_onset or carrier) order by id",
    )
    .bind(findings)
    .fetch_all(conn)
    .await?)
}

/// A ClinVar alert as a reader may have it: what it says, the file it names and its day.
#[derive(Debug, Clone)]
pub struct ShownAlert {
    pub payload: Value,
    pub document_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

/// The change an alert tells of.
#[derive(sqlx::FromRow)]
struct AlertEvent {
    id: Uuid,
    sensitive: bool,
    unconfirmed: bool,
    release_from: Option<String>,
    release_to: String,
    document_id: Option<Uuid>,
    created_at: DateTime<Utc>,
}

/// A ClinVar alert as a reader of `profile` may have it, or None when the alert does not
/// show. For a minor, an alert about a change the minor rule keeps back would say that a result is hidden
/// (#561), so it does not show: not in a list, a count or a decision. This is decided on each read and
/// nothing stored changes, so the alert shows once the person is of age. It also shows when another
/// current file of the person has the same change and the rule lets that one show, as the list of changes
/// does; no second alert is raised for it. It then tells of that change alone: its id, releases, words, file and
/// day, whatever the stored alert says. An alert of an adult always shows.
pub async fn alert_shown(conn: &mut PgConnection, item: &ReviewItem, profile: &Profile) -> Result<Option<ShownAlert>> {
    let as_raised = |payload: Value| ShownAlert {
        payload,
        document_id: item.document_id,
        created_at: item.created_at,
    };
    let aom = majority(&mut *conn, profile.household_id).await?;
    let minor = profile.is_minor(today(), aom);
    if !minor && item.payload["withheld"] != true {
        return Ok(Some(as_raised(item.payload.clone())));
    }
    let event: Option<AlertEvent> = sqlx::query_as(
        "select o.id, o.sensitive, d.assay in ('chip', 'chip_imputed') as unconfirmed, o.release_from, o.release_to, \
         d.document_id, o.created_at from genome_event e \
         join genome_event o on o.profile_id = e.profile_id and o.variation_id = e.variation_id \
         and o.release_to = e.release_to join genome_dataset d on d.id = o.dataset_id \
         where e.id = $1 and e.profile_id = $2 and (o.id = e.id or (o.alerted and d.status = 'current' \
         and not exists (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted'))) \
         and not ($3 and (o.sensitive or o.adult_onset or o.carrier)) \
         order by o.id = e.id desc, d.assay in ('chip', 'chip_imputed'), o.created_at, o.id limit 1",
    )
    .bind(item.ref_id)
    .bind(profile.id)
    .bind(minor)
    .fetch_optional(&mut *conn)
    .await?;
    let mut payload = item.payload.clone();
    let Some(event) = event else {
        return Ok((!minor).then(|| as_raised(payload)));
    };
    // Only a minor's alert can show another event than its own: its own is kept back, so nothing of it is told.
    if item.ref_id != Some(event.id) {
        let mut payload = json!({
            "event_id": event.id,
            "withheld": false,
            "unconfirmed": event.unconfirmed,
            "release_from": event.release_from,
            "release_to": event.release_to,
        });
        with_summaries(&mut payload, false, event.unconfirmed);
        return Ok(Some(ShownAlert {
            payload,
            document_id: event.document_id,
            created_at: event.created_at,
        }));
    }
    // Worded as withheld because the rule kept it back: from now on only the switch withholds it. The age of
    // majority is a setting, so the day the alert was raised cannot say whether the rule applied then. An
    // adult's alert about a sensitive change keeps the words it was raised with.
    let raised_for_a_minor = profile.is_minor(item.created_at.date_naive(), aom);
    if payload["withheld"] == true && (!event.sensitive || (profile.genome_sensitive_ui && raised_for_a_minor)) {
        payload["event_id"] = json!(event.id);
        payload["withheld"] = json!(false);
        payload["unconfirmed"] = json!(event.unconfirmed);
        with_summaries(&mut payload, false, event.unconfirmed);
    }
    let mut shown = as_raised(payload);
    if minor {
        // the alert can have come from another change, also one that is kept back: its day would tell of that one
        shown.created_at = event.created_at;
    }
    Ok(Some(shown))
}

/// Before a genome file is retracted: each open ClinVar alert raised through that file moves to the
/// alerted event of the same change (same profile, VariationID and release) in another current
/// dataset of the person whose file stands, a genome file before a chip, then the oldest. For a minor, a change
/// that shows comes before one that is kept back, so the alert moves to the change that [`alert_shown`] tells of.
/// The alert keeps standing while a file still shows the change. Returns the items moved; the caller dismisses
/// the rest.
pub async fn hand_over_alerts(conn: &mut PgConnection, document_id: Uuid) -> Result<Vec<Uuid>> {
    let open = ownhealth_core::review_locks::lock_clinvar_handover_items(conn, document_id).await?;
    let mut moved = Vec::new();
    let owner: Option<Uuid> =
        sqlx::query_scalar("select profile_id from genome_dataset where document_id = $1 limit 1")
            .bind(document_id)
            .fetch_optional(&mut *conn)
            .await?;
    let profile = match owner {
        Some(id) => get_profile(&mut *conn, id).await?,
        None => None,
    };
    let minor = match &profile {
        Some(p) => is_minor_now(&mut *conn, p).await?,
        None => false,
    };
    for (item, mut payload) in open {
        let other: Option<(Uuid, String, Option<Uuid>, Option<String>)> = sqlx::query_as(
            "select g2.id, d2.assay, d2.document_id, g2.release_from from review_item r join genome_event g on g.id = r.ref_id \
             join genome_event g2 on g2.profile_id = g.profile_id and g2.variation_id = g.variation_id \
             and g2.release_to = g.release_to and g2.alerted and g2.id <> g.id \
             join genome_dataset d2 on d2.id = g2.dataset_id \
             where r.id = $1 and d2.status = 'current' and d2.document_id is distinct from $2 \
             and not exists (select 1 from document doc where doc.id = d2.document_id and doc.status = 'retracted') \
             order by $3 and (g2.sensitive or g2.adult_onset or g2.carrier), \
             d2.assay in ('chip', 'chip_imputed'), g2.created_at, g2.id limit 1",
        )
        .bind(item)
        .bind(document_id)
        .bind(minor)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((event_id, assay, doc, release_from)) = other else {
            continue;
        };
        let unconfirmed = matches!(assay.as_str(), "chip" | "chip_imputed");
        let withheld = payload["withheld"].as_bool().unwrap_or(true);
        payload["event_id"] = json!(event_id);
        payload["unconfirmed"] = json!(unconfirmed);
        payload["release_from"] = json!(release_from);
        with_summaries(&mut payload, withheld, unconfirmed);
        sqlx::query("update review_item set ref_id = $2, document_id = $3, payload = $4 where id = $1")
            .bind(item)
            .bind(event_id)
            .bind(doc)
            .bind(&payload)
            .execute(&mut *conn)
            .await?;
        moved.push(item);
    }
    Ok(moved)
}

/// A variant as two files can be compared: its place and its trimmed alleles.
type Site = (Key, (String, String));

/// A record of a snapshot, with what decides who may have it.
#[derive(sqlx::FromRow)]
struct KnownRecord {
    dataset_id: Uuid,
    /// The genome has no calls VCF: its findings alone brought the record in.
    facts_only: bool,
    variation_id: i64,
    significance: String,
    stars: i16,
    release_date: NaiveDate,
    /// The record's gene, for the reader's gate. It is never shown.
    gene: Option<String>,
    chrom: Option<String>,
    pos: Option<i64>,
    ref_allele: Option<String>,
    alt_allele: Option<String>,
}

impl KnownRecord {
    /// Only our own class vocabulary is given, never the release's free text.
    fn now(&self) -> Value {
        json!({"class": class_of(&self.significance), "stars": self.stars, "release": self.release_date.to_string()})
    }

    fn site(&self) -> Option<Site> {
        let rank = contig_rank(self.chrom.as_deref()?)?;
        let alleles = trim_alleles(self.ref_allele.as_deref()?, self.alt_allele.as_deref()?);
        Some(((rank, self.pos?), alleles))
    }
}

/// The records in the snapshots of current datasets whose file is not retracted, the oldest release first. Only a
/// snapshot whose release is on or before `as_of` counts: the store did not know a later one on that date.
async fn known_records(conn: &mut PgConnection, profile_id: Uuid, as_of: NaiveDate) -> Result<Vec<KnownRecord>> {
    Ok(sqlx::query_as(
        "select c.dataset_id, d.vcf_blob is null as facts_only, c.variation_id, c.significance, c.stars, \
         c.release_date, c.gene, c.chrom, c.pos, c.ref_allele, c.alt_allele from clinvar_carried c \
         join genome_dataset d on d.id = c.dataset_id where d.profile_id = $1 and d.status = 'current' \
         and not exists (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted') \
         and c.release_date <= $2 and c.significance <> $3 order by c.release_date, c.variation_id",
    )
    .bind(profile_id)
    .bind(as_of)
    .bind(FACTS_BASELINE)
    .fetch_all(conn)
    .await?)
}

/// `clinvar_now` for the findings of one profile: per ClinVar VariationID, the classification in the
/// newest release compared ([`known_records`]), and the record's gene beside it.
pub async fn now_by_variation(
    conn: &mut PgConnection,
    profile_id: Uuid,
    as_of: NaiveDate,
) -> Result<HashMap<i64, (Value, Option<String>)>> {
    let records = known_records(conn, profile_id, as_of).await?;
    Ok(records
        .into_iter()
        .map(|r| (r.variation_id, (r.now(), r.gene)))
        .collect())
}

/// The variants that a finding on the reader's list cites.
fn cited_sites(finding: &Value) -> Vec<Site> {
    let text = |v: &Value, key: &str| v[key].as_str().unwrap_or_default().to_string();
    let variants = finding["variants"].as_array().into_iter().flatten();
    variants
        .filter_map(|v| {
            let key = (contig_rank(v["chrom"].as_str()?)?, v["pos"].as_i64()?);
            Some((key, trim_alleles(&text(v, "ref"), &text(v, "alt"))))
        })
        .collect()
}

/// Add `clinvar_now` to every finding in a `Findings` JSON whose `clinvar.variation_id` is in a
/// snapshot known at `as_of`. Findings with nothing compared yet stay as they are. The record passes
/// the reader's gate as its event does: a sensitive gene (ClinVar's or at the cited position) needs
/// the sensitive switch, and a minor sees no sensitive or carrier-panel record.
///
/// While the minor rule applies, only a record at a variant that the finding itself cites counts, and without a calls
/// VCF a finding that shows must have that variant in the same file. So the value never comes from a finding kept
/// back, and of several files the newest one that passes gives it.
pub async fn attach_now(
    conn: &mut PgConnection,
    profile_id: Uuid,
    as_of: NaiveDate,
    gate: &crate::Gate,
    findings: &mut Value,
) -> Result<()> {
    let records = known_records(&mut *conn, profile_id, as_of).await?;
    if records.is_empty() {
        return Ok(());
    }
    let mut shown_sites: HashMap<Uuid, HashSet<Site>> = HashMap::new();
    if gate.minor {
        for r in records.iter().filter(|r| r.facts_only) {
            if shown_sites.contains_key(&r.dataset_id) {
                continue;
            }
            let sites = fact_sites(&mut *conn, r.dataset_id).await?;
            let shown = sites.into_iter().filter(|s| s.alt_called && !s.kept_back());
            shown_sites.insert(r.dataset_id, shown.map(|s| (s.key, s.alleles)).collect());
        }
    }
    let of_a_shown_finding = |r: &KnownRecord, cited: &[Site]| {
        r.site().is_some_and(|site| {
            cited.contains(&site)
                && (!r.facts_only
                    || shown_sites
                        .get(&r.dataset_id)
                        .is_some_and(|sites| sites.contains(&site)))
        })
    };
    let mut by_variation: HashMap<i64, Vec<&KnownRecord>> = HashMap::new();
    for r in &records {
        by_variation.entry(r.variation_id).or_default().push(r);
    }
    for f in findings
        .get_mut("findings")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let Some(vid) = f.pointer("/clinvar/variation_id").and_then(Value::as_i64) else {
            continue;
        };
        let cited = cited_sites(f);
        let newest_first = by_variation.get(&vid).into_iter().flatten().rev();
        let mut passing = newest_first.filter(|r| !gate.minor || of_a_shown_finding(r, &cited));
        let Some(record) = passing.next() else {
            continue;
        };
        let site = f["variants"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|v| v["clinvar_variation_id"].as_i64() == Some(vid));
        let chrom = site.and_then(|v| v["chrom"].as_str()).unwrap_or_default();
        let pos = site.and_then(|v| v["pos"].as_i64()).unwrap_or_default();
        let sensitive = is_sensitive_gene(record.gene.as_deref()) || sensitive_gene_at(chrom, pos).is_some();
        let carrier = !carrier_spans_overlapping(chrom, pos, pos).is_empty();
        if (sensitive && !gate.sensitive) || (gate.minor && (sensitive || carrier)) {
            continue;
        }
        if let Some(o) = f.as_object_mut() {
            o.insert("clinvar_now".into(), record.now());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_and_stars_follow_clinvar_wording() {
        assert_eq!(class_of("Pathogenic/Likely_pathogenic"), "plp");
        assert_eq!(class_of("Likely_pathogenic,_low_penetrance"), "plp");
        assert_eq!(class_of("Conflicting_classifications_of_pathogenicity"), "conflicting");
        assert_eq!(class_of("Uncertain_significance"), "vus");
        assert_eq!(class_of("Benign/Likely_benign"), "blb");
        assert_eq!(class_of("drug_response"), "other");
        assert_eq!(stars_of("practice_guideline"), 4);
        assert_eq!(stars_of("reviewed_by_expert_panel"), 3);
        assert_eq!(stars_of("criteria_provided,_multiple_submitters,_no_conflicts"), 2);
        assert_eq!(stars_of("criteria_provided,_conflicting_classifications"), 1);
        assert_eq!(stars_of("criteria_provided,_single_submitter"), 1);
        assert_eq!(stars_of("no_assertion_criteria_provided"), 0);
        assert_eq!(stars_of("no_classification_provided"), 0);
    }

    #[test]
    fn trimming_matches_split_multiallelic_records() {
        assert_eq!(trim_alleles("GT", "GTT"), ("G".into(), "GT".into()));
        assert_eq!(trim_alleles("atct", "a"), ("ATCT".into(), "A".into()));
        assert_eq!(contig_rank("chrX"), Some(23));
        assert_eq!(contig_rank("MT"), Some(25));
        assert_eq!(contig_rank("7"), Some(7));
        assert_eq!(contig_rank("NW_009646201.1"), None);
    }

    #[test]
    fn every_template_has_es_and_en() {
        let keys: BTreeSet<String> = templates().into_iter().map(|(k, _, _)| k).collect();
        for k in &keys {
            for lang in ["en", "es"] {
                assert!(
                    TEMPLATES[k]
                        .get(lang)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty()),
                    "{k} {lang}"
                );
            }
        }
        assert!(keys.len() >= 12, "{keys:?}");
    }
}
