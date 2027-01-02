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
//!
//! Each record is compared twice: with all findings together, for a person of age, and with the findings that show
//! alone, for the guardians of a minor ([`Apart`]). A finding that is kept back is compared alone too, for the guardians
//! once it shows. When two of these tell the same, one event is stored for both readers ([`other_reader_sql`]).
//!
//! Each reader has their own alert of a change, and [`settle`] is the only place that makes, moves or ends one. While the
//! person is a minor, it also passes what the guardians were told on to the person, for the day they come of age.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::hash::Hash;
use std::io::{self, BufRead, Read};
use std::path::Path;
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::access::{Profile, get_profile, majority, today};
use ownhealth_core::blobs::{BlobOwner, BlobReader, BlobStore};
use ownhealth_core::lock_set::lock_clinvar_turn;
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

#[derive(Clone)]
struct BaselineRow {
    significance: String,
    stars: i16,
    release_date: Option<NaiveDate>,
    site: Option<(String, i64, String, String)>,
}

impl BaselineRow {
    /// The genome file is what was known before.
    fn facts() -> BaselineRow {
        BaselineRow {
            significance: FACTS_BASELINE.into(),
            stars: 0,
            release_date: None,
            site: None,
        }
    }

    /// The release of `day` had no such record.
    fn absent(day: Option<NaiveDate>) -> BaselineRow {
        BaselineRow {
            significance: ABSENT_BASELINE.into(),
            stars: 0,
            release_date: day,
            site: None,
        }
    }

    /// The class of a row in the release of `day`.
    fn of(c: &Carried, day: NaiveDate) -> BaselineRow {
        BaselineRow {
            significance: c.significance.clone(),
            stars: c.stars,
            release_date: Some(day),
            site: Some(site_of(c)),
        }
    }

    /// Whether this is the class of the last release itself, and not one that waits from before it.
    fn is_of(&self, last: Option<NaiveDate>) -> bool {
        last.is_some() && self.release_date == last
    }

    fn place(&self) -> Option<Site> {
        let (chrom, pos, r, a) = self.site.as_ref()?;
        contig_rank(chrom).map(|rank| ((rank, *pos), trim_alleles(r, a)))
    }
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
    /// The release has the record with another class too.
    conflicting: bool,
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

impl Carried {
    fn place(&self) -> Site {
        (self.key, trim_alleles(&self.reference, &self.alt))
    }
}

/// The row that counts when a release has a record number more than once, at two variants or with two classes. `tier`:
/// how well a row fits its reader, the lowest first; None: it is not one of theirs. Among equals the class that says
/// more comes first, then the stars, and last the name of the gene. The order of the rows in the file does not count.
fn pick<'c>(rows: &[&'c Carried], tier: impl Fn(&Carried) -> Option<u8>) -> Option<&'c Carried> {
    let class = |c: &Carried| match class_of(&c.significance) {
        "plp" => 0,
        "conflicting" => 1,
        "vus" => 2,
        "other" => 3,
        _ => 4,
    };
    let fits = rows.iter().filter_map(|c| tier(c).map(|t| (t, *c)));
    let first = fits.min_by_key(|(t, c)| {
        let gene = (c.gene.is_none(), c.gene.clone());
        (*t, class(c), -c.stars, c.place(), c.significance.clone(), gene)
    });
    first.map(|(_, c)| c)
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
    fn is_at(&self, place: &Site) -> bool {
        self.key == place.0 && self.alleles == place.1
    }

    /// Whether the site names a row of a release, which stands at `place`, by its number or by its variant.
    fn names(&self, c: &Carried, place: &Site) -> bool {
        self.variation_id == Some(c.variation_id) || self.is_at(place)
    }

    /// Whether the minor rule keeps the finding back while the person is a minor.
    fn kept_back(&self) -> bool {
        self.sensitive || self.adult_onset || self.carrier
    }
}

/// What one comparison tells of a record.
#[derive(Debug, PartialEq)]
struct Told {
    kind: &'static str,
    sensitive: bool,
    adult_onset: bool,
    carrier: bool,
    old: Value,
    new: Value,
    release_from: Option<String>,
    alerted: bool,
    fact_id: Option<String>,
}

/// What every record of one run is compared with.
struct Run<'a> {
    is_current: bool,
    /// The person is a minor now.
    minor: bool,
    first_run: bool,
    /// The ClinVar release of the genome file.
    facts_release: Option<&'a str>,
    prev_date: Option<NaiveDate>,
}

impl Run<'_> {
    /// The change of the record `c` for the findings `active` that name it, against what was known before. `waited`:
    /// the baseline is of an earlier release than the last one, because its findings were withdrawn since.
    fn tell(
        &self,
        c: &Carried,
        mut active: Vec<&FactSite>,
        baseline: Option<&BaselineRow>,
        waited: bool,
    ) -> Option<Told> {
        // A record whose baseline is still the genome file is compared as on a first comparison.
        let from_facts = baseline.is_some_and(|b| b.significance == FACTS_BASELINE);
        let was_absent = baseline.is_some_and(|b| b.significance == ABSENT_BASELINE);
        let first_run = self.first_run || from_facts;
        let prev_class = baseline.filter(|_| !from_facts && !was_absent);
        let last = match self.prev_date {
            Some(d) => Some(d.to_string()),
            None => self.facts_release.map(str::to_string),
        };
        let release_from = if from_facts {
            self.facts_release.map(str::to_string)
        } else if let Some(b) = baseline.filter(|_| waited) {
            b.release_date.map(|d| d.to_string()).or(last)
        } else {
            last
        };
        active.sort_by_key(|s| !s.plp);
        let fact = active.first().copied();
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
        let kind =
            event_kind(old.as_ref(), new_class, c.stars, first_run).or(moved.then_some("significance_changed"))?;
        let gene = c.gene.as_deref();
        let sensitive = fact.is_some_and(|f| f.sensitive)
            || is_sensitive_gene(gene)
            || sensitive_gene_at(&c.chrom, c.key.1).is_some();
        let adult_onset = fact.is_some_and(|f| f.adult_onset);
        let carrier = match fact {
            Some(f) => f.carrier,
            None => !carrier_spans_overlapping(&c.chrom, c.key.1, c.key.1).is_empty(),
        };
        let minor_gated = self.minor && (sensitive || adult_onset || carrier);
        let shown_plp = match fact {
            Some(f) if f.plp => !f.hidden && !minor_gated,
            _ => old.as_ref().and_then(|o| o.stars).unwrap_or(0) >= ALERT_MIN_STARS && !minor_gated,
        };
        let alerted = self.is_current && alerts(kind, old.as_ref(), c.stars, is_sf_gene(gene), shown_plp);
        let old = match &old {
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
        Some(Told {
            kind,
            sensitive,
            adult_onset,
            carrier,
            old,
            new: json!({"class": new_class, "significance": c.significance, "stars": c.stars}),
            release_from,
            alerted,
            fact_id: fact.map(|f| f.fact_id.clone()),
        })
    }
}

/// The row of a record that is on file when no finding that shows names it: one at the variant of a finding comes first.
fn row_of_all<'c>(rows: &[&'c Carried], naming: &[&FactSite]) -> Option<&'c Carried> {
    pick(rows, |c| {
        let place = c.place();
        let named = naming.iter().any(|s| s.names(c, &place));
        Some(match (naming.iter().any(|s| s.is_at(&place) && !s.withdrawn), named) {
            (true, _) => 0,
            (false, true) => 1,
            (false, false) => 2,
        })
    })
}

/// The comparison of the findings that show, without what is known of a finding that the minor rule keeps back
/// (#600). It runs for a person of every age. A finding that is kept back is compared alone, so that nothing of
/// another one comes with it when it shows one day.
///
/// Each withdrawn finding keeps its own waiting class. The findings that show share theirs, because a guardian reads
/// all of them.
struct Apart<'a> {
    sites: &'a [FactSite],
    /// The genome has a calls VCF: its records are there whatever the findings are.
    vcf: bool,
    /// The records of the last release compared, with their places. Empty at the start ([`starts`]).
    carried: HashMap<i64, BaselineRow>,
    first_run: bool,
    /// This comparison sets the start ([`starts`]).
    starts: bool,
    prev_date: Option<NaiveDate>,
    waiting: HashMap<(String, i64), BaselineRow>,
    next: HashMap<(String, i64), BaselineRow>,
}

impl<'a> Apart<'a> {
    /// Whether the person has these alleles whatever a finding kept back says: with no calls VCF, the alleles come
    /// from the findings alone.
    fn shown_brings(&self, place: &Site) -> bool {
        let mut here = self
            .sites
            .iter()
            .filter(|s| s.alt_called && s.key == place.0 && s.alleles == place.1)
            .peekable();
        self.vcf || here.peek().is_none() || here.any(|s| !s.kept_back())
    }

    /// The findings that show among those that name a record, or each one kept back alone.
    fn groups(named: &[&'a FactSite]) -> Vec<Vec<&'a FactSite>> {
        let (kept_back, shown): (Vec<_>, Vec<_>) = named.iter().copied().partition(|s| s.kept_back());
        let mut groups: Vec<Vec<&FactSite>> = Vec::new();
        if !shown.is_empty() {
            groups.push(shown);
        }
        for s in kept_back {
            match groups
                .iter_mut()
                .find(|g| g[0].kept_back() && g[0].fact_id == s.fact_id)
            {
                Some(group) => group.push(s),
                None => groups.push(vec![s]),
            }
        }
        groups
    }

    /// Whether a record at `place` is there because of this group, and not of another finding alone.
    fn brings(&self, group: &[&FactSite], place: &Site) -> bool {
        if group.iter().all(|s| s.kept_back()) {
            self.vcf || group.iter().any(|s| s.key == place.0 && s.alleles == place.1)
        } else {
            self.shown_brings(place)
        }
    }

    /// The class of the last release, if it had the record at a place of the findings of this group: at any of their
    /// variants, not only at those that name the row of today. With a calls VCF the record can have stood at the variant
    /// of another finding, which says nothing of this group.
    fn last_class(&self, group: &[&FactSite], vid: i64) -> Option<&BaselineRow> {
        let of_group = |s: &&FactSite| group.iter().any(|g| g.fact_id == s.fact_id);
        let all: Vec<&FactSite> = self.sites.iter().filter(of_group).collect();
        let own = |place: &Site| all.is_empty() || all.iter().any(|s| s.variation_id == Some(vid) || s.is_at(place));
        self.carried.get(&vid).filter(|b| match b.place() {
            Some(place) => self.brings(&all, &place) && own(&place),
            None => self.vcf,
        })
    }

    /// What was known before of the record for this group, and whether it is older than the last release. None: the last
    /// release had no such record, or this is the first comparison. At the start it is what the genome file says.
    fn baseline(&self, group: &[&FactSite], vid: i64) -> Option<(BaselineRow, bool)> {
        // A finding without a waiting class was compared last time, and then nothing waits for the group.
        let waiting: Option<Vec<&BaselineRow>> = group
            .iter()
            .map(|s| self.waiting.get(&(s.fact_id.clone(), vid)))
            .collect();
        if let Some(newest) = waiting.and_then(|rows| rows.into_iter().max_by_key(|b| b.release_date)) {
            return Some((newest.clone(), true));
        }
        match self.last_class(group, vid) {
            Some(last) => Some((last.clone(), false)),
            None => self.starts.then(|| (BaselineRow::facts(), true)),
        }
    }

    fn wait(&mut self, group: &[&FactSite], vid: i64, row: &BaselineRow) {
        for s in group {
            self.next.insert((s.fact_id.clone(), vid), row.clone());
        }
    }

    /// The sites that name a row of the record, by its number or by its variant.
    fn naming(&self, rows: &[&Carried]) -> Vec<&'a FactSite> {
        let places: Vec<Site> = rows.iter().map(|c| c.place()).collect();
        let vid = rows.first().map(|c| c.variation_id);
        let sites: &'a [FactSite] = self.sites;
        let here = |s: &FactSite| places.iter().any(|p| s.is_at(p));
        sites
            .iter()
            .filter(|s| (s.variation_id.is_some() && s.variation_id == vid) || here(s))
            .collect()
    }

    /// The row of a record that counts for the findings that show: one that they name. If only a finding kept back
    /// names the record, there is none, also when the calls have it at another variant too: that row would be there
    /// because of the finding. A record that no finding names has the row that says more. `naming`: [`Apart::naming`]
    /// of these rows.
    fn row_shown<'c>(&self, rows: &[&'c Carried], naming: &[&FactSite]) -> Option<&'c Carried> {
        pick(rows, |c| {
            let place = c.place();
            let named: Vec<&&FactSite> = naming.iter().filter(|s| s.names(c, &place)).collect();
            if naming.is_empty() {
                return Some(2);
            }
            let shown = || named.iter().filter(|s| !s.kept_back());
            if shown().next().is_none() || !self.shown_brings(&place) {
                return None;
            }
            Some(u8::from(!shown().any(|s| s.is_at(&place) && !s.withdrawn)))
        })
    }

    /// The row of a record that counts for one finding kept back.
    fn row_alone<'c>(&self, rows: &[&'c Carried], naming: &[&FactSite], s: &FactSite) -> Option<&'c Carried> {
        pick(rows, |c| {
            let place = c.place();
            let mut named = naming
                .iter()
                .filter(|o| o.fact_id == s.fact_id && o.names(c, &place))
                .peekable();
            let any = named.peek().is_some();
            let cited = named.any(|o| o.is_at(&place));
            (cited || (self.vcf && any)).then_some(u8::from(!cited))
        })
    }

    /// Compare the rows of one record in this release: what the findings that show tell together, or, if none names the
    /// record, what each one kept back tells. With the row of each, and whether the findings that show were compared with
    /// the genome file: at the start, or later for a finding that was withdrawn then.
    fn compare<'c>(&mut self, run: &Run<'_>, rows: &[&'c Carried], today: NaiveDate) -> Vec<(&'c Carried, Told, bool)> {
        let naming = self.naming(rows);
        let of = |c: &Carried, own: &dyn Fn(&FactSite) -> bool| -> Vec<&'a FactSite> {
            let place = c.place();
            let named = naming.iter().copied().filter(|s| s.names(c, &place) && own(s));
            named.collect()
        };
        let shown = self.row_shown(rows, &naming);
        let kept = shown.or_else(|| row_of_all(rows, &naming));
        let of_shown = shown.and_then(|c| {
            let group = of(c, &|s| !s.kept_back());
            let change = self.compare_group(run, c, &group);
            change.map(|(t, from_file)| (c, t, from_file))
        });
        let mut told: Vec<_> = of_shown.into_iter().collect();
        // Each finding kept back is compared alone, with its own row. It adds nothing to the change of one that shows.
        let mut done: HashSet<&str> = HashSet::new();
        for s in naming.iter().filter(|s| s.kept_back()) {
            if !done.insert(&s.fact_id) {
                continue;
            }
            let own = |o: &FactSite| o.fact_id == s.fact_id;
            let Some(c) = self.row_alone(rows, &naming, s) else {
                continue;
            };
            let change = self.compare_group(run, c, &of(c, &own));
            // the snapshot keeps one row per record: another one is kept here, as the class of this release
            if !s.withdrawn && kept.is_some_and(|other| !std::ptr::eq(other, c)) {
                self.next
                    .insert((s.fact_id.clone(), c.variation_id), BaselineRow::of(c, today));
            }
            if shown.is_none() {
                told.extend(change.map(|(t, _)| (c, t, false)));
            }
        }
        told
    }

    /// Compare one row with what was known before for `group`, and say whether that is the genome file. Empty: no finding
    /// names the row.
    fn compare_group(&mut self, run: &Run<'_>, c: &Carried, group: &[&'a FactSite]) -> Option<(Told, bool)> {
        let vid = c.variation_id;
        if self.starts && group.is_empty() {
            return None;
        }
        let baseline = if group.is_empty() {
            self.last_class(group, vid).map(|b| (b.clone(), false))
        } else {
            self.baseline(group, vid)
        };
        if !group.is_empty() && group.iter().all(|s| s.withdrawn) {
            let row = baseline.map(|(b, _)| b).unwrap_or_else(|| {
                if self.first_run {
                    BaselineRow::facts()
                } else {
                    BaselineRow::absent(self.prev_date)
                }
            });
            self.wait(group, vid, &row);
            return None;
        }
        for s in group {
            self.next.remove(&(s.fact_id.clone(), vid));
        }
        let active: Vec<&FactSite> = group.iter().copied().filter(|s| !s.withdrawn).collect();
        let (row, waited) = baseline.map_or((None, false), |(b, waited)| (Some(b), waited));
        let told = run.tell(c, active, row.as_ref(), waited);
        let from_file = row.is_some_and(|b| b.significance == FACTS_BASELINE);
        // the start is no news: only what has an alert is told
        told.filter(|t| !self.starts || t.alerted).map(|t| (t, from_file))
    }

    /// Keep what was known of each record that this release omits while its findings are withdrawn. `places`: where the
    /// release has its records.
    fn keep_omitted(&mut self, places: &HashMap<i64, Vec<Site>>) {
        // the class of the last release waits for a withdrawn finding only
        let (sites, last) = (self.sites, self.prev_date);
        self.next.retain(|(id, vid), b| {
            places.contains_key(vid) || !b.is_of(last) || sites.iter().any(|s| s.fact_id == *id && s.withdrawn)
        });
        let mut vids: BTreeSet<i64> = self.sites.iter().filter_map(|s| s.variation_id).collect();
        vids.extend(self.carried.keys());
        for vid in vids {
            let last = self.carried.get(&vid).and_then(BaselineRow::place);
            let sites: &'a [FactSite] = self.sites;
            let named: Vec<&'a FactSite> = sites
                .iter()
                .filter(|s| {
                    s.variation_id == Some(vid) || last.as_ref().is_some_and(|p| s.key == p.0 && s.alleles == p.1)
                })
                .collect();
            for group in Self::groups(&named) {
                let there = places
                    .get(&vid)
                    .into_iter()
                    .flatten()
                    .any(|place| self.brings(&group, place));
                let kept = group.iter().any(|s| self.next.contains_key(&(s.fact_id.clone(), vid)));
                if there || kept || !group.iter().all(|s| s.withdrawn) {
                    continue;
                }
                let row = if self.first_run {
                    Some(BaselineRow::facts())
                } else {
                    self.baseline(&group, vid).map(|(b, _)| b)
                };
                if let Some(row) = row {
                    self.wait(&group, vid, &row);
                }
            }
        }
    }
}

/// SQL that is true when the ClinVar event `event` (a `genome_event` alias) is not for this reader (`genome_event_reader`).
/// An event from an app before migration 1929 is the person's alone. `minor` is the minor rule for this reader now.
///
/// A guardian also reads no event that only the raw calls bring ([`crate::withdrawal::supported_until_retracted_sql`]).
/// A finding still counts after its file was retracted: a closed alert and a stored change of that file stay on file, and
/// each reader decides whether it lists the changes of a retracted file.
pub fn other_reader_sql(event: &str, minor: bool) -> String {
    other_reader_at_sql(event, minor, "null")
}

/// [`other_reader_sql`] with the withdrawals that hold at the instant `param` (null: now).
fn other_reader_at_sql(event: &str, minor: bool, param: &str) -> String {
    let marked = format!("exists (select 1 from genome_event_reader gr where gr.event_id = {event}.id");
    if minor {
        let supported = crate::withdrawal::supported_until_retracted_sql(event, param);
        format!("(not {marked} and gr.minor is not false and not gr.older) or not {supported})")
    } else {
        format!("{marked} and gr.minor)")
    }
}

/// SQL that is true when the guardians of a minor cannot read the ClinVar event `event` now, and so have no alert of it:
/// it is not theirs ([`other_reader_sql`]), the minor rule keeps it back, or its finding is withdrawn at the instant
/// `param` (null: now).
fn hidden_from_guardians_sql(event: &str, param: &str) -> String {
    format!(
        "({event}.sensitive or {event}.adult_onset or {event}.carrier or {} or {})",
        other_reader_at_sql(event, true, param),
        crate::withdrawal::withdrawn_event_sql(event, param, true, true)
    )
}

/// Leave one line for each genome file, record and release. A reader can have more than one change there, once a finding
/// that was kept back shows. `line` gives what a row is about, and its place: the first one stays.
pub fn one_line_each<T, K: Eq + Hash, P: Ord>(rows: &mut Vec<T>, line: impl Fn(&T) -> (K, P)) {
    let mut first: HashMap<K, P> = HashMap::new();
    for (key, place) in rows.iter().map(&line) {
        if first.get(&key).is_none_or(|best| place < *best) {
            first.insert(key, place);
        }
    }
    rows.retain(|row| {
        let (key, place) = line(row);
        first.get(&key) == Some(&place)
    });
}

/// The events of these persons, who are of age, that only their guardians read. An entry of the access log names what
/// was read at the time, so it can name one that nobody can open any more.
pub async fn events_not_read_of_age(conn: &mut PgConnection, persons: &[Uuid]) -> Result<HashSet<String>> {
    let sql = format!(
        "select e.id::text from genome_event e where e.profile_id = any($1) and {}",
        other_reader_sql("e", false)
    );
    let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(persons)
        .fetch_all(conn)
        .await?;
    Ok(ids.into_iter().collect())
}

/// An entry of the access log without the ids in `gone` ([`events_not_read_of_age`]). Nothing stands in their place, and
/// the entry keeps what was done and when. The stored log does not change.
pub fn without_events(entry: &mut Value, gone: &HashSet<String>) {
    if let Some(ids) = entry.get_mut("resource_ids").and_then(Value::as_array_mut) {
        ids.retain(|id| !id.as_str().is_some_and(|id| gone.contains(id)));
    }
}

/// (fact id, category, sensitive, adult onset, carrier, fact, withdrawn) of one finding row.
type FactSiteRow = (String, String, bool, bool, bool, sqlx::types::Json<Value>, bool);

/// The dataset's finding sites, withdrawn ones included and marked as of `at` (None: `now()`): a
/// withdrawn finding still supplies its carried allele to a facts-only comparison, so the dataset's
/// baseline stays whole while the finding is withdrawn and a restore does not read as a ClinVar
/// change. The comparison holds back the events of a record only withdrawn findings name.
async fn fact_sites(conn: &mut PgConnection, dataset_id: Uuid, at: Option<DateTime<Utc>>) -> Result<Vec<FactSite>> {
    let on_file = crate::withdrawal::on_file(&mut *conn).await?;
    let sql = format!(
        "select f.fact_id, f.category, f.sensitive, f.adult_onset, f.carrier, f.fact, {} from genome_finding f \
         where f.dataset_id = $1 and f.status in ('current', 'superseded') order by f.fact_id",
        crate::withdrawal::withdrawn_sql("f", "$2", on_file)
    );
    let mut query = sqlx::query_as::<_, FactSiteRow>(sqlx::AssertSqlSafe(sql)).bind(dataset_id);
    if on_file {
        query = query.bind(at);
    }
    let rows = query.fetch_all(conn).await?;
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
    /// The release from which the changes for a minor's guardians are compared anew ([`starts`]). It is the same whatever
    /// the genome has and whatever changed. None for a person of age: their comparison went on.
    pub starts_release: Option<NaiveDate>,
    /// An app from before migration 1929 compared the genome last, so the next release that is compared sets that start.
    /// False for a person of age, and for a genome that was never compared.
    pub starts_next: bool,
    pub src: String,
}

/// Every retained genome dataset of `profile_id` with its ClinVar comparison state, newest first.
/// Retracted datasets and datasets whose backing document was retracted are excluded. `minor` is the minor rule for this
/// reader now.
pub async fn list_dataset_comparisons(
    conn: &mut PgConnection,
    profile_id: Uuid,
    minor: bool,
) -> Result<Vec<DatasetComparison>> {
    Ok(sqlx::query_as(
        "select d.id, d.assay, d.imported_at, d.status as lifecycle, \
         nullif(btrim(d.db_versions ->> 'clinvar'), '') as facts_release, \
         d.clinvar_compared as last_compared_release, \
         d.clinvar_state as state, d.clinvar_basis as basis, d.src_id as src, \
         case when s.here then s.start end as starts_release, \
         $2 and d.clinvar_compared is not null and s.here is not true as starts_next \
         from genome_dataset d cross join lateral (select bool_or(s.release_date = d.clinvar_compared) as here, \
         max(s.release_date) filter (where s.starts and $2) as start from clinvar_finding_state s \
         where s.dataset_id = d.id) s \
         where d.profile_id = $1 and d.status in ('current', 'superseded') \
         and not exists (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted') \
         order by d.imported_at desc, d.id desc",
    )
    .bind(profile_id)
    .bind(minor)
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

/// Whether the findings that show ([`Apart`]) start anew: the dataset was compared with a release, `prev`, and has no
/// row in `clinvar_finding_state` for it. This comparison then compares them with the genome file, tells only what has
/// an alert, and stores its rows for the next release. It can be of the same release as the last one. What the person
/// of age reads goes on from the stored rows.
async fn starts(conn: &mut PgConnection, dataset: Uuid, prev: Option<NaiveDate>) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select $2::date is not null and not exists \
         (select 1 from clinvar_finding_state where dataset_id = $1 and release_date = $2)",
    )
    .bind(dataset)
    .bind(prev)
    .fetch_one(conn)
    .await?)
}

/// The class that the newest alert of the guardians tells of this record, open or closed, from before `release` and of a
/// genome file that stands, with withdrawals as they are at `when`. None: they have none.
async fn guardians_know(
    conn: &mut PgConnection,
    profile: Uuid,
    record: i64,
    release: &str,
    when: DateTime<Utc>,
) -> Result<Option<Value>> {
    let mut ask = crate::withdrawal::without_jit(&mut *conn).await?;
    let class: Option<Option<Value>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select e.new -> 'class' from clinvar_alert a join review_item r on r.id = a.item_id \
         join genome_event e on e.id = r.ref_id join genome_dataset d on d.id = e.dataset_id \
         where a.minor and a.profile_id = $1 and a.variation_id = $2 and a.release_to < $3 and {FILE_STANDS} and not {} \
         order by a.release_to desc limit 1",
        hidden_from_guardians_sql("e", "$4")
    )))
    .bind(profile)
    .bind(record)
    .bind(release)
    .bind(when)
    .fetch_optional(&mut *ask)
    .await?;
    crate::withdrawal::jit_as_before(ask).await?;
    Ok(class.flatten())
}

/// What the comparison of the findings that show ([`Apart`]) needs from the store.
async fn load_apart<'a>(
    conn: &mut PgConnection,
    ds: &DatasetRow,
    prev_date: Option<NaiveDate>,
    sites: &'a [FactSite],
    carried: &HashMap<i64, BaselineRow>,
    starts: bool,
) -> Result<Apart<'a>> {
    let mut apart = Apart {
        sites,
        vcf: ds.vcf.is_some(),
        carried: if starts { HashMap::new() } else { carried.clone() },
        first_run: prev_date.is_none(),
        starts,
        prev_date,
        waiting: HashMap::new(),
        next: HashMap::new(),
    };
    if starts {
        return Ok(apart);
    }
    type WaitingRow = (String, i64, String, i16, Option<NaiveDate>);
    let rows: Vec<WaitingRow> = sqlx::query_as(
        "select fact_id, variation_id, significance, stars, release_date from clinvar_finding_baseline \
         where dataset_id = $1",
    )
    .bind(ds.id)
    .fetch_all(&mut *conn)
    .await?;
    for (fact_id, vid, significance, stars, release_date) in rows {
        let row = BaselineRow {
            significance,
            stars,
            release_date,
            site: None,
        };
        apart.waiting.insert((fact_id, vid), row);
    }
    apart.next = apart.waiting.clone();
    Ok(apart)
}

/// The place of a row as it is stored: chromosome, position and trimmed alleles.
fn site_of(c: &Carried) -> (String, i64, String, String) {
    let (reference, alt) = trim_alleles(&c.reference, &c.alt);
    (c.chrom.clone(), c.key.1, reference, alt)
}

/// Store one event of the record `c` with who reads it: the guardians of a minor (true), a person of age (false), or
/// both (None).
async fn store_event(
    conn: &mut PgConnection,
    ds: &DatasetRow,
    c: &Carried,
    site: &(String, i64, String, String),
    t: &Told,
    release_to: &str,
    reader: Option<bool>,
) -> Result<Uuid> {
    let event_id: Uuid = sqlx::query_scalar(
        "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
         carrier, old, new, release_from, release_to, alerted, fact_id, chrom, pos, ref_allele, alt_allele) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18) returning id",
    )
    .bind(ds.profile_id)
    .bind(ds.id)
    .bind(c.variation_id)
    .bind(t.kind)
    .bind(c.gene.as_deref())
    .bind(t.sensitive)
    .bind(t.adult_onset)
    .bind(t.carrier)
    .bind(&t.old)
    .bind(&t.new)
    .bind(t.release_from.as_deref())
    .bind(release_to)
    .bind(t.alerted)
    .bind(t.fact_id.as_deref())
    .bind(&site.0)
    .bind(site.1)
    .bind(&site.2)
    .bind(&site.3)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query("insert into genome_event_reader (event_id, minor) values ($1, $2)")
        .bind(event_id)
        .bind(reader)
        .execute(&mut *conn)
        .await?;
    Ok(event_id)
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
    lock_clinvar_turn(&mut tx, &[ds.profile_id]).await?;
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
    let starts = starts(&mut tx, ds.id, prev_date).await?;
    // the start compares also the release that an older app compared last
    let same_release = starts && prev_date == Some(date);
    if prev_date.is_some_and(|p| p >= date) && !same_release {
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
    // A withdrawal or a restore saved while this check waited can have a stamp later than the transaction's start, and
    // then `now()` does not see it. One instant for every withdrawal question in this check.
    let when: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    let sites = fact_sites(&mut tx, ds.id, Some(when)).await?;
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
    let carried = match read {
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
                },
            )
        },
    )
    .collect();

    let first_run = prev_date.is_none();
    let release_to = date.to_string();
    let run = Run {
        is_current,
        minor,
        first_run,
        facts_release: facts_release.as_deref(),
        prev_date,
    };
    let mut apart = load_apart(&mut tx, ds, prev_date, &sites, &prev_carried, starts).await?;
    // Where the release has each record. It can have one more than once.
    let mut places: HashMap<i64, Vec<Site>> = HashMap::new();
    // Each carried record in this release: the dataset's current ClinVar classification.
    let mut snapshot: Vec<SnapshotRow> = Vec::new();
    // Where each record stands by a row of the findings that show.
    let mut shown_at: Vec<Value> = Vec::new();
    // Frozen comparison baselines for records named only by withdrawn findings.
    let mut next_frozen: HashMap<i64, BaselineRow> = HashMap::new();
    let mut stored: Vec<Uuid> = Vec::new();
    let mut rows_of: HashMap<i64, Vec<&Carried>> = HashMap::new();
    for c in &carried {
        rows_of.entry(c.variation_id).or_default().push(c);
    }
    for first in &carried {
        let Some(rows) = rows_of.remove(&first.variation_id) else {
            continue;
        };
        places.insert(first.variation_id, rows.iter().map(|c| c.place()).collect());
        let naming = apart.naming(&rows);
        // for all findings together the first row of the file counts
        let c = first;
        let place: Site = c.place();
        // Always record this release's actual classification in `clinvar_carried`: of several rows, the one that
        // counts for the findings that show. If they name none, it is the row of the others, and no guardian reads it
        // ([`attach_now`]).
        let shown = apart.row_shown(&rows, &naming);
        let of_shown = shown.filter(|_| naming.iter().any(|s| !s.kept_back()));
        if let Some(row) = of_shown.or(ds.vcf.is_some().then_some(first)) {
            let (chrom, pos, r, a) = site_of(row);
            shown_at.push(json!({"id": row.variation_id, "chrom": chrom, "pos": pos, "ref": r, "alt": a}));
        }
        let kept = shown.or_else(|| row_of_all(&rows, &naming)).unwrap_or(first);
        let site = site_of(kept);
        let conflicting = rows
            .iter()
            .any(|r| !same_significance(&r.significance, &kept.significance) || r.stars != kept.stars);
        snapshot.push(SnapshotRow {
            conflicting,
            variation_id: kept.variation_id,
            gene: kept.gene.clone(),
            significance: kept.significance.clone(),
            stars: kept.stars,
            chrom: site.0,
            pos: site.1,
            ref_allele: site.2,
            alt_allele: site.3,
        });
        let named: Vec<&FactSite> = naming.iter().copied().filter(|s| s.names(c, &place)).collect();
        // The comparison baseline before this release: a frozen pre-withdrawal baseline takes
        // precedence over the previous release's carried classification.
        let frozen = prev_frozen.get(&c.variation_id);
        let baseline = frozen.or_else(|| prev_carried.get(&c.variation_id));
        // A record only withdrawn findings name makes no event while they are withdrawn, and its
        // frozen comparison baseline stays separate from `clinvar_carried`: after a restore,
        // `clinvar_now` describes this release, while the next comparison still diffs against what
        // was known before withdrawal.
        let of_all = if same_release {
            // all findings together were compared with this release: a class that waits goes on waiting
            let other_row = (!std::ptr::eq(kept, c)).then(|| BaselineRow::of(c, date));
            if let Some(row) = frozen.cloned().or(other_row) {
                next_frozen.insert(c.variation_id, row);
            }
            None
        } else if !named.is_empty() && named.iter().all(|s| s.withdrawn) {
            let row = baseline.cloned().unwrap_or_else(|| {
                if first_run {
                    BaselineRow::facts()
                } else {
                    BaselineRow::absent(prev_date)
                }
            });
            next_frozen.insert(
                c.variation_id,
                BaselineRow {
                    site: row.site.clone().or_else(|| Some(site_of(c))),
                    ..row
                },
            );
            None
        } else {
            if !std::ptr::eq(kept, c) {
                // the snapshot has the other row
                next_frozen.insert(c.variation_id, BaselineRow::of(c, date));
            }
            let active = named.iter().copied().filter(|s| !s.withdrawn).collect();
            run.tell(c, active, baseline, frozen.is_some())
        };
        let mut told: Vec<(Option<bool>, &Carried, Told)> = Vec::new();
        for (row, mut t, from_file) in apart.compare(&run, &rows, date) {
            // A genome file whose comparison starts after another one's repeats no alert that the guardians have: the
            // change is in the list without one. A later change of the same file is news, whatever its class.
            if from_file && t.alerted {
                let known = guardians_know(&mut tx, ds.profile_id, c.variation_id, &release_to, when).await?;
                t.alerted = known.as_ref() != Some(&t.new["class"]);
            }
            told.push((Some(true), row, t));
        }
        // the same change for the person of age: where the two agree, one event serves both readers
        if let Some(all) = of_all {
            match told.iter_mut().find(|(_, row, t)| *t == all && row.place() == place) {
                Some((reader, _, _)) => *reader = None,
                None => told.push((Some(false), c, all)),
            }
        }
        // the report counts what the person's reader has now, and for a minor every change
        report.events += usize::from(told.iter().any(|(reader, _, _)| minor || *reader != Some(true)));
        for (reader, row, t) in &told {
            stored.push(store_event(&mut tx, ds, row, &site_of(row), t, &release_to, *reader).await?);
        }
    }
    // Retain pending frozen baselines whenever this release omits the record, whether the finding
    // is still withdrawn or has since been restored: the baseline is consumed only when the record
    // returns in `carried` and is compared.
    for (vid, baseline) in &prev_frozen {
        // the class of the last release itself, kept for a record with two rows, waits for withdrawn findings only
        let waits = || {
            let place = baseline.place();
            let named = |s: &&FactSite| {
                s.variation_id == Some(*vid) || place.as_ref().is_some_and(|p| s.key == p.0 && s.alleles == p.1)
            };
            let mut named = sites.iter().filter(named).peekable();
            named.peek().is_some() && named.all(|s| s.withdrawn)
        };
        if !places.contains_key(vid) && (!baseline.is_of(prev_date) || waits()) {
            next_frozen.insert(*vid, baseline.clone());
        }
    }
    // Retain carried baselines for exclusively-withdrawn records even when this release omits them,
    // so restoration does not lose the pre-withdrawal comparison baseline. Legacy pre-1899 carried
    // rows have no stored site; when the dataset has a withdrawn allele-only finding and no finding
    // explicitly names the variation by id, conservatively retain the siteless baseline so omission
    // behaves as if the release had not happened. Active findings keep normal removal otherwise.
    let has_withdrawn_allele_only = sites.iter().any(|s| s.withdrawn && s.variation_id.is_none());
    for (vid, baseline) in &prev_carried {
        if places.contains_key(vid) || next_frozen.contains_key(vid) {
            continue;
        }
        let place = baseline.place();
        let named: Vec<&FactSite> = sites
            .iter()
            .filter(|s| {
                s.variation_id == Some(*vid) || place.as_ref().is_some_and(|p| s.key == p.0 && s.alleles == p.1)
            })
            .collect();
        if (!named.is_empty() && named.iter().all(|s| s.withdrawn))
            || (baseline.site.is_none() && named.is_empty() && has_withdrawn_allele_only)
        {
            next_frozen.insert(*vid, baseline.clone());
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
            if places.contains_key(&vid) || next_frozen.contains_key(&vid) {
                continue;
            }
            let mut named = sites
                .iter()
                .filter(|o| o.variation_id == Some(vid) || (o.key == s.key && o.alleles == s.alleles));
            if named.all(|o| o.withdrawn) {
                next_frozen.insert(
                    vid,
                    BaselineRow {
                        site: Some((s.chrom.clone(), s.key.1, s.alleles.0.clone(), s.alleles.1.clone())),
                        ..BaselineRow::facts()
                    },
                );
            }
        }
    }
    apart.keep_omitted(&places);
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
    let conflicting: Vec<bool> = snapshot.iter().map(|s| s.conflicting).collect();
    sqlx::query(
        "insert into clinvar_carried \
         (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, ref_allele, alt_allele, \
         conflicting) select $1, $2, * from unnest($3::bigint[], $4::text[], $5::text[], $6::smallint[], \
         $7::text[], $8::bigint[], $9::text[], $10::text[], $11::boolean[])",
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
    .bind(&conflicting)
    .execute(&mut *tx)
    .await?;
    // An event from before migration 1902 gets its site while a release still has its record: the next
    // release may drop the record, and the snapshot with it. A line takes its place only from a row of its own finding.
    sqlx::query(
        "update genome_event e set chrom = c.chrom, pos = c.pos, ref_allele = c.ref, alt_allele = c.alt from ( \
         select false as kept, r.* from jsonb_to_recordset($2) as r(id bigint, chrom text, pos bigint, ref text, alt text) \
         union all select true, variation_id, chrom, pos, ref_allele, alt_allele from clinvar_carried where dataset_id = $1) c \
         where e.dataset_id = $1 and c.id = e.variation_id and e.pos is null \
         and c.kept = (e.sensitive or e.adult_onset or e.carrier)",
    )
    .bind(ds.id)
    .bind(sqlx::types::Json(&shown_at))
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
                    f_chroms.push(None);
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
    let waiting: Vec<Value> = apart
        .next
        .iter()
        .map(|((fact_id, vid), b)| {
            json!({"fact_id": fact_id, "variation_id": vid, "significance": b.significance, "stars": b.stars,
                   "release_date": b.release_date})
        })
        .collect();
    sqlx::query("delete from clinvar_finding_baseline where dataset_id = $1")
        .bind(ds.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "insert into clinvar_finding_baseline (dataset_id, fact_id, variation_id, significance, stars, release_date) \
         select $1, r.fact_id, r.variation_id, r.significance, r.stars, r.release_date from jsonb_to_recordset($2) \
         as r(fact_id text, variation_id bigint, significance text, stars smallint, release_date date)",
    )
    .bind(ds.id)
    .bind(Value::Array(waiting))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into clinvar_finding_state (dataset_id, release_date, starts) values ($1, $2, $3) \
         on conflict do nothing",
    )
    .bind(ds.id)
    .bind(date)
    .bind(starts)
    .execute(&mut *tx)
    .await?;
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
    // the report counts a new alert of the person's reader now, and for a minor each change with a new one
    let made = settle(&mut tx, &profile, stored, None, Some(when)).await?;
    let made = made.iter().filter(|(guardians, _, _)| minor || !guardians);
    report.alerts = made
        .map(|(_, release, record)| (release, record))
        .collect::<HashSet<_>>()
        .len();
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

/// SQL that is true when the file of the dataset `d` is not retracted.
const FILE_STANDS: &str = "d.status <> 'retracted' and not exists \
    (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted')";

/// A change with an alert, of a genome file that stands.
#[derive(sqlx::FromRow)]
struct AlertedChange {
    id: Uuid,
    variation_id: i64,
    release_from: Option<String>,
    release_to: String,
    sensitive: bool,
    kept_back: bool,
    document_id: Option<Uuid>,
    chip: bool,
    /// The guardians of a minor can read it now.
    for_guardians: bool,
    /// The person can read it once they are of age.
    for_person: bool,
}

impl AlertedChange {
    /// What the review item says. Nothing that names the variant or the way its class moved goes into it: a reviewer
    /// may lack read:genome or read:sensitive, and the subject's switch may change later. The kind stays on
    /// `genome_event`, read through the gated events route by event_id.
    fn payload(&self, withheld: bool) -> Value {
        let mut payload = json!({
            "event_id": self.id,
            "withheld": withheld,
            "unconfirmed": self.chip,
            "release_from": self.release_from,
            "release_to": self.release_to,
        });
        with_summaries(&mut payload, withheld, self.chip);
        payload
    }
}

/// A stored alert, as [`settle`] follows it.
#[derive(sqlx::FromRow)]
struct StoredAlert {
    id: Uuid,
    /// The guardians' alert, or the person's.
    minor: bool,
    counts: bool,
    open: bool,
    withheld: bool,
    variation_id: i64,
    release_to: String,
    chip: bool,
    /// Its genome file is the one that is retracted now.
    file_goes: bool,
    /// Its reader can still read its change, and the file of it stands.
    reads: bool,
}

impl StoredAlert {
    /// Tell of `to` instead: another file with the same change. The words stay, but for what the file is. An alert that
    /// did not count any more is open again.
    async fn move_to(&mut self, conn: &mut PgConnection, to: &AlertedChange) -> Result<()> {
        sqlx::query("update review_item set ref_id = $2, document_id = $3, payload = payload || $4 where id = $1")
            .bind(self.id)
            .bind(to.id)
            .bind(to.document_id)
            .bind(to.payload(self.withheld))
            .execute(&mut *conn)
            .await?;
        self.chip = to.chip;
        if !self.counts && self.minor {
            sqlx::query(
                "update review_item set status = 'open', decided_by = null, decided_at = null, \
                 decision_reason = null where id = $1",
            )
            .bind(self.id)
            .execute(&mut *conn)
            .await?;
            self.open = true;
            self.count(conn, true).await?;
        }
        Ok(())
    }

    async fn count(&mut self, conn: &mut PgConnection, counts: bool) -> Result<()> {
        sqlx::query("update clinvar_alert set counts = $2 where item_id = $1")
            .bind(self.id)
            .bind(counts)
            .execute(conn)
            .await?;
        self.counts = counts;
        Ok(())
    }
}

/// Bring the stored alerts of a person in line with the changes on file. Each reader has at most one alert that counts
/// for a record and a release, and closing it says nothing of the other reader's.
///
/// - The guardians have an alert of the first change that alerts and that they can read now. It follows when they cannot
///   read its change any more or its file is retracted. Once they closed it, it does not come back.
/// - The person of age has an alert of a change in `new` alone. It moves only when its file is retracted.
/// - If no other file has the change of a retracted file, the alert does not count any more, and the caller closes it. A
///   new file with the change gives the person an alert again.
///
/// Which alerts are stored depends on the reader and the minor rule, never on the switch for sensitive results or a
/// right. `new`: the changes stored just now. `retracted`: the file that is retracted in this transaction. The caller
/// holds [`lock_clinvar_turn`] with the person's row in share mode, or that row `FOR NO KEY UPDATE`. A decision holds that
/// row in share mode too, so `settle` locks each alert of the person before it reads whether it is open: one that was
/// decided meanwhile counts as closed. Returns whose alert was made, with its release and record.
async fn settle(
    conn: &mut PgConnection,
    profile: &Profile,
    new: Vec<Uuid>,
    retracted: Option<Uuid>,
    when: Option<DateTime<Utc>>,
) -> Result<Vec<(bool, String, i64)>> {
    // A withdrawal or a restore in this transaction, or saved while the caller waited, can have a stamp later than the
    // transaction's start, and then `now()` does not see it. One instant for all that is asked here.
    let when: DateTime<Utc> = match when {
        Some(at) => at,
        None => {
            sqlx::query_scalar("select clock_timestamp()")
                .fetch_one(&mut *conn)
                .await?
        }
    };
    let minor = is_minor_now(&mut *conn, profile).await?;
    let mut new: HashSet<Uuid> = new.into_iter().collect();
    if minor {
        new.extend(pass_on(&mut *conn, profile.id, when).await?);
    }
    ownhealth_core::review_locks::lock_clinvar_alerts(&mut *conn, profile.id).await?;
    // a current file before a replaced one, a genome file before a chip, then the oldest
    let mut ask = crate::withdrawal::without_jit(&mut *conn).await?;
    let changes: Vec<AlertedChange> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select e.id, e.variation_id, e.release_from, e.release_to, e.sensitive, e.adult_onset or e.carrier as kept_back, \
         d.document_id, d.assay in ('chip', 'chip_imputed') as chip, not {} as for_guardians, not {} as for_person \
         from genome_event e join genome_dataset d on d.id = e.dataset_id \
         where e.profile_id = $1 and e.alerted and {FILE_STANDS} and ($2::uuid is null or d.document_id is distinct from $2) \
         order by d.status <> 'current', d.assay in ('chip', 'chip_imputed'), e.created_at, e.fact_id, e.id",
        hidden_from_guardians_sql("e", "$3"),
        other_reader_sql("e", false)
    )))
    .bind(profile.id)
    .bind(retracted)
    .bind(when)
    .fetch_all(&mut *ask)
    .await?;
    let mut alerts: Vec<StoredAlert> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select r.id, a.minor, a.counts, r.status = 'open' as open, \
         coalesce((r.payload ->> 'withheld')::boolean, true) as withheld, a.variation_id, a.release_to, \
         d.assay in ('chip', 'chip_imputed') as chip, d.document_id is not distinct from $2 and $2 is not null as file_goes, \
         {FILE_STANDS} and ($2::uuid is null or d.document_id is distinct from $2) \
         and not (a.minor and {}) as reads \
         from clinvar_alert a join review_item r on r.id = a.item_id join genome_event e on e.id = r.ref_id \
         join genome_dataset d on d.id = e.dataset_id where a.profile_id = $1 order by r.created_at, r.id",
        hidden_from_guardians_sql("e", "$3")
    )))
    .bind(profile.id)
    .bind(retracted)
    .bind(when)
    .fetch_all(&mut *ask)
    .await?;
    crate::withdrawal::jit_as_before(ask).await?;
    let of_changes = changes.iter().map(|c| (c.release_to.clone(), c.variation_id));
    let of_alerts = alerts.iter().map(|a| (a.release_to.clone(), a.variation_id));
    let told: BTreeSet<(String, i64)> = of_changes.chain(of_alerts).collect();
    let mut made = Vec::new();
    for (release, record) in told {
        for guardians in [true, false] {
            let read: Vec<&AlertedChange> = changes
                .iter()
                .filter(|c| c.variation_id == record && c.release_to == release)
                .filter(|c| if guardians { c.for_guardians } else { c.for_person })
                .collect();
            let mut theirs: Vec<&mut StoredAlert> = alerts
                .iter_mut()
                .filter(|a| a.minor == guardians && a.variation_id == record && a.release_to == release)
                .collect();
            for alert in &mut theirs {
                let moves = if guardians {
                    !alert.reads
                } else {
                    alert.file_goes && alert.open
                };
                match read.first() {
                    Some(to) if moves => alert.move_to(&mut *conn, to).await?,
                    _ if alert.file_goes && (alert.open || !guardians) => alert.count(&mut *conn, false).await?,
                    _ => {}
                }
            }
            // the guardians get what they can read, and the person what is new
            let Some(first) = read.iter().find(|c| guardians || new.contains(&c.id)) else {
                continue;
            };
            theirs.retain(|a| a.counts);
            if theirs.is_empty() {
                make_alert(&mut *conn, profile, first, guardians, minor).await?;
                made.push((guardians, release.clone(), record));
            } else if theirs.iter().all(|a| a.chip)
                && !first.chip
                && let Some(alert) = theirs.iter().find(|a| a.open)
            {
                // an open alert of a chip becomes the confirmed one of a genome file
                sqlx::query("update review_item set ref_id = $2, document_id = $3, payload = $4 where id = $1")
                    .bind(alert.id)
                    .bind(first.id)
                    .bind(first.document_id)
                    .bind(first.payload(withheld_at_first(first, profile, minor)))
                    .execute(&mut *conn)
                    .await?;
            }
        }
    }
    Ok(made)
}

/// Whether a new alert of `change` says only that a withheld result changed.
fn withheld_at_first(change: &AlertedChange, profile: &Profile, minor: bool) -> bool {
    (minor && (change.sensitive || change.kept_back)) || (change.sensitive && !profile.genome_sensitive_ui)
}

async fn make_alert(
    conn: &mut PgConnection,
    profile: &Profile,
    change: &AlertedChange,
    guardians: bool,
    minor: bool,
) -> Result<()> {
    let item = create_item(
        &mut *conn,
        &ReviewItemIn {
            kind: ALERT_KIND.into(),
            household_id: Some(profile.household_id),
            profile_id: Some(profile.id),
            payload: change.payload(withheld_at_first(change, profile, minor)),
            reasons: vec!["clinvar_change".into()],
            ref_table: Some("genome_event".into()),
            ref_id: Some(change.id),
            document_id: change.document_id,
            ..ReviewItemIn::default()
        },
    )
    .await?;
    sqlx::query(
        "insert into clinvar_alert (item_id, profile_id, variation_id, release_to, minor, for_a_minor) \
         values ($1, $2, $3, $4, $5, $6)",
    )
    .bind(item)
    .bind(profile.id)
    .bind(change.variation_id)
    .bind(&change.release_to)
    .bind(guardians)
    .bind(minor)
    .execute(conn)
    .await?;
    Ok(())
}

/// A change of a record in one genome file, as [`pass_on`] reads it.
#[derive(sqlx::FromRow)]
struct PassedOn {
    id: Uuid,
    dataset_id: Uuid,
    variation_id: i64,
    release_to: String,
    class: Option<String>,
    alerted: bool,
    /// The person reads it once they are of age.
    for_person: bool,
    /// The guardians alone have it.
    for_guardians: bool,
    guardians_read: bool,
    /// An app from before migration 1929 stored it. Nothing alters it.
    older: bool,
}

/// While the person is a minor, what the guardians were told becomes the person's too, for the day they come of age: a
/// change of a release that the person has no line for, if it says another class than their last line or is news to them.
/// News is a change with an alert whose class is not the one of their own last alert for the record and file. If they
/// have a line for that release, that line gets the alert, but only of a change that the guardians can read: a line that
/// both read must not follow a finding that is kept back. `when`: the instant of the caller's [`settle`]. Returns the
/// changes that are new to the person.
async fn pass_on(conn: &mut PgConnection, profile: Uuid, when: DateTime<Utc>) -> Result<Vec<Uuid>> {
    // of one release, the line of all findings together is the person's last one
    let mut ask = crate::withdrawal::without_jit(&mut *conn).await?;
    let mut lines: Vec<PassedOn> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select e.id, e.dataset_id, e.variation_id, e.release_to, e.new ->> 'class' as class, e.alerted, \
         m.minor is not true as for_person, coalesce(m.minor and not m.older, false) as for_guardians, \
         coalesce(m.minor and not m.older, false) and not {} as guardians_read, coalesce(m.older, true) as older \
         from genome_event e left join genome_event_reader m on m.event_id = e.id where e.profile_id = $1 \
         and exists (select 1 from genome_event o join genome_event_reader g on g.event_id = o.id \
         where o.dataset_id = e.dataset_id and o.variation_id = e.variation_id and g.minor and not g.older) \
         order by e.dataset_id, e.variation_id, e.release_to, e.created_at, m.minor is not distinct from false, \
         e.fact_id, e.id",
        hidden_from_guardians_sql("e", "$2")
    )))
    .bind(profile)
    .bind(when)
    .fetch_all(&mut *ask)
    .await?;
    crate::withdrawal::jit_as_before(ask).await?;
    let mut new = Vec::new();
    for lines in lines.chunk_by_mut(|a, b| (a.dataset_id, a.variation_id) == (b.dataset_id, b.variation_id)) {
        for at in 0..lines.len() {
            if !lines[at].for_guardians {
                continue;
            }
            let release = lines[at].release_to.clone();
            let class = lines[at].class.clone();
            let known = |l: &&PassedOn| l.for_person && l.release_to <= release;
            let told = lines.iter().filter(known).rfind(|l| l.alerted);
            let news = lines[at].alerted && told.is_none_or(|t| t.class != class);
            let last = lines.iter().rposition(|l| known(&l));
            match last {
                Some(last) if lines[last].release_to == release => {
                    if !news || !lines[at].guardians_read {
                        continue;
                    }
                    if !lines[last].older {
                        sqlx::query("update genome_event set alerted = true where id = $1")
                            .bind(lines[last].id)
                            .execute(&mut *conn)
                            .await?;
                        lines[last].alerted = true;
                        new.push(lines[last].id);
                        continue;
                    }
                }
                Some(last) if !news && lines[last].class == class => continue,
                _ => {}
            }
            sqlx::query("update genome_event_reader set minor = null where event_id = $1")
                .bind(lines[at].id)
                .execute(&mut *conn)
                .await?;
            // they know this release now: an older class that waited for their next comparison waits no more
            sqlx::query(
                "delete from clinvar_withdrawn_baseline b using genome_dataset d where d.id = $1 and b.dataset_id = d.id \
                 and b.variation_id = $2 and d.clinvar_compared::text = $3 \
                 and b.release_date is distinct from d.clinvar_compared",
            )
            .bind(lines[at].dataset_id)
            .bind(lines[at].variation_id)
            .bind(&release)
            .execute(&mut *conn)
            .await?;
            lines[at].for_person = true;
            lines[at].for_guardians = false;
            new.push(lines[at].id);
        }
    }
    Ok(new)
}

/// [`settle`] for a person after something else than a comparison: a withdrawal, a restore, the check at the start of
/// the app, or a new age of majority. The caller holds the locks that [`settle`] names.
pub async fn settle_alerts(conn: &mut PgConnection, person: Uuid) -> Result<()> {
    if let Some(profile) = get_profile(&mut *conn, person).await? {
        settle(conn, &profile, Vec::new(), None, None).await?;
    }
    Ok(())
}

/// [`settle`] while a genome file is retracted, before its document is marked: each open alert of that file moves to
/// another file that stands and has the same change. The caller dismisses the ones that stay, and holds the person's
/// row `FOR NO KEY UPDATE`.
pub async fn hand_over_alerts(conn: &mut PgConnection, document_id: Uuid) -> Result<()> {
    let owner: Option<Uuid> =
        sqlx::query_scalar("select profile_id from genome_dataset where document_id = $1 limit 1")
            .bind(document_id)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(owner) = owner
        && let Some(profile) = get_profile(&mut *conn, owner).await?
    {
        settle(conn, &profile, Vec::new(), Some(document_id), None).await?;
    }
    Ok(())
}

/// The persons of a household with a genome file on record, in the order of the lock order.
pub async fn persons_with_genome(conn: &mut PgConnection, household: Uuid) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select id from profile p where household_id = $1 \
         and exists (select 1 from genome_dataset d where d.profile_id = p.id) order by id",
    )
    .bind(household)
    .fetch_all(conn)
    .await?)
}

/// The persons among `persons` that the minor rule applies to today: their guardians read, and not they themselves.
pub async fn minors_among(conn: &mut PgConnection, persons: &[Uuid]) -> Result<Vec<Uuid>> {
    let mut minors = Vec::new();
    for &person in persons {
        if let Some(profile) = get_profile(&mut *conn, person).await?
            && is_minor_now(&mut *conn, &profile).await?
        {
            minors.push(person);
        }
    }
    Ok(minors)
}

/// Leave out the alerts whose change the guardians of a minor cannot read now, or is not on file, with one query for all
/// of `items`. `minors`: the profiles that the minor rule applied to when the list was asked. Whose an alert is, the list
/// itself asks by them. The household can change its age of majority after that: an alert whose reader changed is left
/// out too. Together they leave out what [`alert_shown`] does not show, so nobody has to ask it for each alert that stays.
pub async fn leave_out_hidden_alerts(
    conn: &mut PgConnection,
    items: &mut Vec<ReviewItem>,
    minors: &[Uuid],
) -> Result<()> {
    let person = |i: &ReviewItem| i.profile_id.filter(|_| i.kind == ALERT_KIND);
    let persons: Vec<Uuid> = items
        .iter()
        .filter_map(person)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let of_a_minor = |i: &ReviewItem| person(i).is_some_and(|id| minors.contains(&id));
    if items.iter().any(of_a_minor) {
        let events: Vec<Uuid> = items
            .iter()
            .filter(|i| of_a_minor(i))
            .filter_map(|i| i.ref_id)
            .collect();
        let mut ask = crate::withdrawal::without_jit(&mut *conn).await?;
        let read: HashSet<(Uuid, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select e.id, e.profile_id from genome_event e where e.id = any($1) and not {}",
            hidden_from_guardians_sql("e", "null")
        )))
        .bind(&events)
        .fetch_all(&mut *ask)
        .await?
        .into_iter()
        .collect();
        crate::withdrawal::jit_as_before(ask).await?;
        items.retain(|i| !of_a_minor(i) || i.ref_id.zip(i.profile_id).is_some_and(|of| read.contains(&of)));
    }
    // last, so that it is as late as the single check of an alert
    let now = minors_among(&mut *conn, &persons).await?;
    items.retain(|i| person(i).is_none_or(|id| now.contains(&id) == minors.contains(&id)));
    Ok(())
}

/// The payload of a ClinVar alert as a reader of `profile` may have it, or None when they do not have it: the alert is
/// the one of the other reader, or the change it tells of does not show to the guardians of a minor now. An alert about
/// a change that is kept back would say that a result is hidden (#561), so it is in no list, count or decision.
///
/// An alert keeps the words it was made with, except for age: words that say that a result is withheld, because the minor
/// rule applied when it was made, follow the switch for sensitive results once the person is of age.
pub async fn alert_shown(conn: &mut PgConnection, item: &ReviewItem, profile: &Profile) -> Result<Option<Value>> {
    let aom = majority(&mut *conn, profile.household_id).await?;
    let minor = profile.is_minor(today(), aom);
    let stored: Option<(bool, Option<bool>)> =
        sqlx::query_as("select minor, for_a_minor from clinvar_alert where item_id = $1")
            .bind(item.id)
            .fetch_optional(&mut *conn)
            .await?;
    // an alert without a row is from an older app: it is the person's
    let (of_guardians, for_a_minor) = stored.unwrap_or((false, None));
    if of_guardians != minor {
        return Ok(None);
    }
    let mut payload = item.payload.clone();
    if !minor && payload["withheld"] != true {
        return Ok(Some(payload));
    }
    let hidden = if minor {
        hidden_from_guardians_sql("e", "null")
    } else {
        "false".into()
    };
    let mut ask = crate::withdrawal::without_jit(&mut *conn).await?;
    let event: Option<(bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select e.sensitive, {hidden} from genome_event e where e.id = $1 and e.profile_id = $2"
    )))
    .bind(item.ref_id)
    .bind(profile.id)
    .fetch_optional(&mut *ask)
    .await?;
    crate::withdrawal::jit_as_before(ask).await?;
    let Some((sensitive, hidden)) = event else {
        return Ok((!minor).then_some(payload));
    };
    if hidden {
        return Ok(None);
    }
    // an older app did not keep the fact, and asked the day the alert was made
    let for_a_minor = for_a_minor.unwrap_or_else(|| profile.is_minor(item.created_at.date_naive(), aom));
    if payload["withheld"] == true && (!sensitive || (profile.genome_sensitive_ui && for_a_minor)) {
        payload["withheld"] = json!(false);
        let unconfirmed = payload["unconfirmed"] == true;
        with_summaries(&mut payload, false, unconfirmed);
    }
    Ok(Some(payload))
}

/// A variant as two files can be compared: its place and its trimmed alleles.
type Site = (Key, (String, String));

/// A record of a snapshot, with what decides who may have it.
#[derive(sqlx::FromRow)]
struct KnownRecord {
    dataset_id: Uuid,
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
    /// The release has the record with another class too.
    conflicting: bool,
    /// An app from before migration 1929 kept the record.
    older: bool,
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
        "select c.dataset_id, c.variation_id, c.significance, c.stars, \
         c.release_date, c.gene, c.chrom, c.pos, c.ref_allele, c.alt_allele, c.conflicting, \
         s.dataset_id is null as older from clinvar_carried c \
         join genome_dataset d on d.id = c.dataset_id \
         left join clinvar_finding_state s on s.dataset_id = d.id and s.release_date = c.release_date \
         where d.profile_id = $1 and d.status = 'current' \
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
/// While the minor rule applies, only a record at a variant that the finding itself cites counts, and a finding that
/// shows must have that variant in the same file. So the value never comes from a finding kept back, and of several
/// files the newest one that passes gives it. A record that only the calls of a file have does not count, as with the
/// list of changes ([`other_reader_sql`]).
///
/// Between an upgrade and the first release after it, the rows are the ones of the older app ([`starts`]). None counts
/// while the minor rule applies: every finding shows the class of its genome file until that release.
///
/// When the release has the record with two classes, the one on file is only said of a finding at its variant, to every
/// reader. Another finding with the same number gets none, because it could be the class of the other row.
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
        for r in &records {
            if shown_sites.contains_key(&r.dataset_id) {
                continue;
            }
            let sites = fact_sites(&mut *conn, r.dataset_id, None).await?;
            let shown = sites.into_iter().filter(|s| s.alt_called && !s.kept_back());
            shown_sites.insert(r.dataset_id, shown.map(|s| (s.key, s.alleles)).collect());
        }
    }
    let of_a_shown_finding = |r: &KnownRecord, cited: &[Site]| {
        let of_own_variant = r.site().is_some_and(|site| {
            let shown = shown_sites.get(&r.dataset_id);
            cited.contains(&site) && shown.is_some_and(|sites| sites.contains(&site))
        });
        !r.older && of_own_variant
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
        let mut passing = newest_first
            .filter(|r| !gate.minor || of_a_shown_finding(r, &cited))
            .filter(|r| !r.conflicting || r.site().is_some_and(|site| cited.contains(&site)));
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

    /// Of any two rows of a record the same one counts in either order, so the order of a release does not count.
    #[test]
    fn the_row_that_counts_does_not_depend_on_the_order() {
        let row = |pos, significance: &str, stars, gene: Option<&str>| Carried {
            key: (3, pos),
            chrom: "3".into(),
            reference: "C".into(),
            alt: "T".into(),
            variation_id: 900040,
            gene: gene.map(str::to_string),
            significance: significance.into(),
            stars,
        };
        let rows = [
            row(700, "Benign", 3, None),
            row(600, "Pathogenic", 1, None),
            row(600, "Pathogenic", 2, None),
            row(600, "Pathogenic", 2, Some("SYNTH3")),
            row(600, "Pathogenic", 2, Some("SYNTH4")),
            row(700, "Pathogenic", 2, None),
            row(600, "Uncertain_significance", 4, None),
        ];
        let any = |_: &Carried| Some(0);
        for (n, a) in rows.iter().enumerate() {
            for b in &rows[n + 1..] {
                let (one, other) = (pick(&[a, b], any), pick(&[b, a], any));
                assert_eq!(
                    one.map(|c| c as *const Carried),
                    other.map(|c| c as *const Carried),
                    "{a:?}, {b:?}"
                );
            }
        }
        let counts = pick(&rows.iter().collect::<Vec<_>>(), any);
        assert_eq!(counts.and_then(|c| c.gene.as_deref()), Some("SYNTH3"));
        // the fit comes before the class
        let own = pick(&rows.iter().collect::<Vec<_>>(), |c| Some(u8::from(c.stars != 3)));
        assert_eq!(own.map(|c| c.significance.as_str()), Some("Benign"));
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
