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
//! alone, for the guardians of a minor ([`Apart`]). When the two tell the same, one event is stored for everyone.
//! When they do not, each is stored with who reads it ([`other_reader_sql`]). So the age of the person changes what
//! is read and never what is stored, and one record tells one change per release to each reader.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::access::{Profile, get_profile, majority, today};
use ownhealth_core::blobs::{BlobOwner, BlobReader, BlobStore};
use ownhealth_core::review::{ReviewItem, ReviewItemIn, create_item, get_item};
use ownhealth_core::{Error, Result};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::blocking;
use crate::clinvar_older::{self, Older};
use crate::sensitive::{acmg_sf_genes, carrier_spans_overlapping, is_sensitive_gene, norm_chrom, sensitive_gene_at};
use crate::vcf::{MAX_LINE, Record};

const WORDING: &str = include_str!("../../../../data/genome/clinvar_alerts.json");
/// The review item of a change that alerts.
pub const ALERT_KIND: &str = "genome_reinterpretation";

/// Why an alert is dismissed when its genome file is retracted.
pub const RETRACTED: &str = "document retracted";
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

pub(crate) fn bad_file(what: &str, message: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("{what}: {message}"))
}

/// A gzipped file or plain text. ClinVar ships `clinvar.vcf.gz` bgzipped, which is a run of gzip
/// members; a copy compressed again with plain `gzip` is one member. The multi-member reader reads both.
pub(crate) fn open_text(path: &Path) -> io::Result<Box<dyn BufRead + Send>> {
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
/// more comes first, then the stars. The order of the rows in the file does not count.
fn pick<'c>(rows: &[&'c Carried], tier: impl Fn(&Carried) -> Option<u8>) -> Option<&'c Carried> {
    let class = |c: &Carried| match class_of(&c.significance) {
        "plp" => 0,
        "conflicting" => 1,
        "vus" => 2,
        "other" => 3,
        _ => 4,
    };
    let fits = rows.iter().filter_map(|c| tier(c).map(|t| (t, *c)));
    let first = fits.min_by_key(|(t, c)| (*t, class(c), -c.stars, c.place(), c.significance.clone()));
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

/// A change on file, as evidence of a class that was told before.
#[derive(sqlx::FromRow)]
struct ToldBefore {
    fact_id: Option<String>,
    variation_id: i64,
    significance: Option<String>,
    stars: Option<i16>,
    release_to: String,
    /// The minor rule keeps the change back.
    kept_back: bool,
    /// No finding of the file stood at the record then. An event that names none does not always say so: an app from
    /// before migration 1897 named one only beside an earlier class.
    of_no_finding: bool,
    chrom: Option<String>,
    pos: Option<i64>,
    ref_allele: Option<String>,
    alt_allele: Option<String>,
}

impl ToldBefore {
    /// Whether the change can be one of a finding of `group`, which has the same record. The record number alone does not
    /// say so. An event with neither a finding nor a place counts, unless it is known that no finding stood there: else
    /// each change that the last release told would be told again.
    fn may_be_of(&self, group: &[&FactSite]) -> bool {
        !self.of_no_finding && self.place().is_none_or(|p| group.iter().any(|s| s.is_at(&p)))
    }

    fn place(&self) -> Option<Site> {
        let rank = contig_rank(self.chrom.as_deref()?)?;
        let alleles = trim_alleles(self.ref_allele.as_deref()?, self.alt_allele.as_deref()?);
        Some(((rank, self.pos?), alleles))
    }

    /// The class that was told.
    fn row(&self) -> Option<BaselineRow> {
        Some(BaselineRow {
            significance: self.significance.clone()?,
            stars: self.stars?,
            release_date: parse_date(&self.release_to),
            site: None,
        })
    }
}

/// The row of a record that counts for all findings together: one at the variant of a finding comes first.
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
    /// The records of the last release compared, with their places.
    carried: HashMap<i64, BaselineRow>,
    first_run: bool,
    /// An older app compared last. The release itself says what it had ([`Apart::take_older`]), and the changes on file
    /// say what was told of it ([`Apart::evidence`]).
    rebuild: bool,
    prev_date: Option<NaiveDate>,
    waiting: HashMap<(String, i64), BaselineRow>,
    next: HashMap<(String, i64), BaselineRow>,
    told_before: Vec<ToldBefore>,
    /// The findings that an older app withdrew and that may have been withdrawn at its last comparison. No release says
    /// which class such a finding had when it was withdrawn.
    unsettled: HashSet<String>,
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

    /// The class of the last release, if it had the record at a place of this group. With a calls VCF the record can
    /// have stood at the variant of another finding, which says nothing of this group.
    fn last_class(&self, group: &[&FactSite], vid: i64) -> Option<&BaselineRow> {
        let own =
            |place: &Site| group.is_empty() || group.iter().any(|s| s.variation_id == Some(vid) || s.is_at(place));
        self.carried.get(&vid).filter(|b| match b.place() {
            Some(place) => self.brings(group, &place) && own(&place),
            None => self.vcf,
        })
    }

    /// What the group itself shows of the time before: the last change that was told of it, or else its genome file.
    /// A finding that is kept back is no source of it, and neither is a class it may have changed.
    fn evidence(&self, group: &[&FactSite], vid: i64) -> BaselineRow {
        let alone = group.iter().any(|s| s.kept_back());
        let own = |e: &&ToldBefore| {
            e.variation_id == vid
                && match &e.fact_id {
                    Some(id) => group.iter().any(|s| s.fact_id == *id) && (alone || !e.kept_back),
                    None => !alone && !e.kept_back && e.may_be_of(group),
                }
        };
        let last = self.told_before.iter().rev().find(own);
        last.and_then(ToldBefore::row).unwrap_or_else(BaselineRow::facts)
    }

    /// What was known before of the record for this group, and whether it waited. None: the last release had no such
    /// record, or this is the first comparison.
    fn baseline(&self, group: &[&FactSite], vid: i64) -> Option<(BaselineRow, bool)> {
        // A finding without a waiting class was compared last time, and then nothing waits for the group.
        let waiting: Option<Vec<&BaselineRow>> = group
            .iter()
            .map(|s| self.waiting.get(&(s.fact_id.clone(), vid)))
            .collect();
        if let Some(newest) = waiting.and_then(|rows| rows.into_iter().max_by_key(|b| b.release_date)) {
            return Some((newest.clone(), true));
        }
        self.last_class(group, vid).map(|b| (b.clone(), false))
    }

    /// Take the release that an older app compared last, as if this version had compared it: the row of each record that
    /// counts for the findings that show, and the class of each finding kept back that has another row. `rows`: its
    /// records at the alleles of the person.
    fn take_older(&mut self, rows: &[Carried], date: NaiveDate) {
        let mut rows_of: HashMap<i64, Vec<&Carried>> = HashMap::new();
        for c in rows {
            rows_of.entry(c.variation_id).or_default().push(c);
        }
        self.carried.clear();
        for (vid, rows) in &rows_of {
            let naming = self.naming(rows);
            let shown = self.row_shown(rows, &naming);
            let Some(kept) = shown.or_else(|| row_of_all(rows, &naming)) else {
                continue;
            };
            for s in naming.iter().filter(|s| s.kept_back()) {
                if let Some(own) = self.row_alone(rows, &naming, s)
                    && !std::ptr::eq(own, kept)
                {
                    self.waiting
                        .insert((s.fact_id.clone(), *vid), BaselineRow::of(own, date));
                }
            }
            self.carried.insert(*vid, BaselineRow::of(kept, date));
        }
        let sites: &'a [FactSite] = self.sites;
        for s in sites.iter().filter(|s| self.unsettled.contains(&s.fact_id)) {
            let own: Vec<&FactSite> = sites.iter().filter(|o| o.fact_id == s.fact_id).collect();
            let mut vids: BTreeSet<i64> = self.told_before.iter().map(|e| e.variation_id).collect();
            vids.retain(|vid| self.evidence(&own, *vid).significance != FACTS_BASELINE);
            let named = |c: &&Carried| s.names(c, &c.place());
            vids.extend(rows.iter().filter(named).map(|c| c.variation_id));
            for vid in vids {
                let told = self.evidence(&own, vid);
                self.waiting.insert((s.fact_id.clone(), vid), told);
            }
        }
        self.next = self.waiting.clone();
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

    /// The row of a record that counts for the findings that show. A row that only a finding kept back brings, or
    /// names, is not one of theirs. `naming`: [`Apart::naming`] of these rows.
    fn row_shown<'c>(&self, rows: &[&'c Carried], naming: &[&FactSite]) -> Option<&'c Carried> {
        pick(rows, |c| {
            let place = c.place();
            let named: Vec<&&FactSite> = naming.iter().filter(|s| s.names(c, &place)).collect();
            if named.is_empty() {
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

    /// Compare the rows of one record in this release. Also gives the row that counts for the findings that show.
    fn compare<'c>(&mut self, run: &Run<'_>, rows: &[&'c Carried], today: NaiveDate) -> Option<(&'c Carried, Told)> {
        let naming = self.naming(rows);
        let of = |c: &Carried, own: &dyn Fn(&FactSite) -> bool| -> Vec<&'a FactSite> {
            let place = c.place();
            let named = naming.iter().copied().filter(|s| s.names(c, &place) && own(s));
            named.collect()
        };
        let shown = self.row_shown(rows, &naming);
        let mut told = shown.and_then(|c| {
            let group = of(c, &|s| !s.kept_back());
            self.compare_group(run, c, &group).map(|t| (c, t))
        });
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
            if !s.withdrawn && shown.is_some_and(|other| !std::ptr::eq(other, c)) {
                self.next
                    .insert((s.fact_id.clone(), c.variation_id), BaselineRow::of(c, today));
            }
            if shown.is_none() && told.is_none() {
                told = change.map(|t| (c, t));
            }
        }
        told
    }

    /// Compare one row with what was known before for `group`. Empty: no finding names the row.
    fn compare_group(&mut self, run: &Run<'_>, c: &Carried, group: &[&'a FactSite]) -> Option<Told> {
        let vid = c.variation_id;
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
        let told = run.tell(c, active.clone(), row.as_ref(), waited);
        if told.is_some() || waited {
            return told;
        }
        let missed = self.never_told(group, vid, row.as_ref()?)?;
        run.tell(c, active, Some(&missed), true)
    }

    /// The class before a change that an older app took for no change, because a finding kept back had the class before
    /// (#600). Only what the reader may see decides: the class of the last release, at a variant of a finding that
    /// shows, and the last change that was told of it. None: that class was told, or nobody can say that it was not.
    fn never_told(&self, group: &[&FactSite], vid: i64, last: &BaselineRow) -> Option<BaselineRow> {
        if !self.rebuild || group.iter().any(|s| s.kept_back()) {
            return None;
        }
        let told = self.evidence(group, vid);
        let missed = if told.significance == FACTS_BASELINE {
            // a first comparison tells a P/LP, or that the P/LP of the genome file is gone, and no other class
            class_of(&last.significance) == "plp" || group.iter().any(|s| s.plp && !s.withdrawn)
        } else {
            !same_significance(&told.significance, &last.significance) || told.stars != last.stars
        };
        missed.then_some(told)
    }

    /// Keep what was known of each record that this release omits while its findings are withdrawn. `places`: where the
    /// release has its records.
    fn keep_omitted(&mut self, places: &HashMap<i64, Vec<Site>>) {
        // the class of the last release waits for a withdrawn finding only
        let (sites, last, unsettled) = (self.sites, self.prev_date, &self.unsettled);
        self.next.retain(|(id, vid), b| {
            // What an older app told of a finding restored since waits too: without it the same class is told again. If
            // nothing was told, the finding is as any other, and its record left.
            let waits = if unsettled.contains(id) {
                b.significance != FACTS_BASELINE
            } else {
                !b.is_of(last)
            };
            places.contains_key(vid) || waits || sites.iter().any(|s| s.fact_id == *id && s.withdrawn)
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
                    self.last_class(&group, vid).cloned()
                };
                if let Some(row) = row {
                    self.wait(&group, vid, &row);
                }
            }
        }
    }
}

/// SQL that is true when an app with migration 1906 made the event `event` and its mark in `genome_event_reader` is
/// missing. It is a fault: nothing says whether a minor's guardian may read the event.
fn unmarked_sql(event: &str) -> String {
    format!(
        "(exists (select 1 from clinvar_finding_state gs where gs.dataset_id = {event}.dataset_id \
         and gs.release_date::text = {event}.release_to) \
         and not exists (select 1 from genome_event_reader gr where gr.event_id = {event}.id))"
    )
}

/// SQL that is true when the ClinVar event `event` (a `genome_event` alias) is not for this reader: it is the reading
/// of the other age, or a guardian would read one whose mark is missing. An event from before migration 1906 has no
/// mark and needs none. `minor` is the minor rule for this reader now.
///
/// A guardian also reads no event that only the raw calls bring ([`crate::withdrawal::supported_sql`]). The same line
/// is missing when a finding that is kept back stands at the variant, and it must not be possible to tell the two apart.
/// A finding still counts after its file was retracted: whether the changes of that file are listed is up to each reader.
pub fn other_reader_sql(event: &str, minor: bool) -> String {
    let other =
        format!("exists (select 1 from genome_event_reader gr where gr.event_id = {event}.id and gr.minor <> {minor})");
    if minor {
        let supported = crate::withdrawal::supported_until_retracted_sql(event);
        format!("({other} or {} or not {supported})", unmarked_sql(event))
    } else {
        other
    }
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

/// The events whose mark is missing ([`unmarked_sql`]). They are logged as an error, by their number alone.
pub async fn unmarked_events(conn: &mut PgConnection) -> Result<i64> {
    let sql = format!("select count(*) from genome_event e where {}", unmarked_sql("e"));
    let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).fetch_one(conn).await?;
    if n > 0 {
        tracing::error!(
            events = n,
            "ClinVar events without a reader mark: no guardian of a minor reads them"
        );
    }
    Ok(n)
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
    /// The dataset waits for a file that is not at hand, so another try can help.
    #[serde(skip)]
    pub again: bool,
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
    let older = clinvar_older::beside(pool, release, None).await?;
    diff_release_in(pool, blobs, release, None, &older).await
}

/// The digest of a release file. It is stored with each comparison, so that a later version can prove which file it was.
fn sha256_of(path: &Path) -> Result<String> {
    clinvar_older::digest_of::<sha2::Sha256>(path).map_err(|e| bad_file("the ClinVar release", e))
}

/// Read a release to its end, and give its date.
pub(crate) fn whole_release(path: &Path) -> Result<NaiveDate> {
    let mut past_the_end = FactAlleles::new(vec![((u8::MAX, i64::MAX), String::new(), String::new())]);
    carried_records(path, &mut past_the_end).map(|(date, _)| date)
}

/// [`diff_release`] for the genomes of one household only (its weekly ClinVar source), or of every
/// household when `household` is None. `older`: the releases that an older app compared last ([`clinvar_older`]).
pub async fn diff_release_in(
    pool: &PgPool,
    blobs: &BlobStore,
    release: &Path,
    household: Option<Uuid>,
    older: &Older,
) -> Result<DiffReport> {
    // Read the whole release once first: a release that is truncated, corrupt or out of order stops
    // the run before any dataset is compared, so it is never reported as a broken genome.
    let path = release.to_path_buf();
    let (date, sha256) = blocking(move || Ok((whole_release(&path)?, sha256_of(&path)?))).await?;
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
    unmarked_events(&mut conn).await?;
    drop(conn);
    let mut reports = Vec::new();
    for ds in datasets {
        reports.push(diff_dataset(pool, blobs, release, (date, &sha256), &ds, older).await?);
    }
    Ok(DiffReport {
        release: date,
        datasets: reports,
    })
}

/// Leave a dataset as it is until the release that an older app compared last is at hand: its history, its alerts and the
/// release it was compared with do not change. The word is the same whatever the cause. `again`: another try can help. If
/// not, the release counts as checked, so that no pass of the scheduler takes the dataset up again for it.
async fn wait_for_older(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    ds: &DatasetRow,
    mut report: DatasetReport,
    date: NaiveDate,
    again: bool,
) -> Result<DatasetReport> {
    sqlx::query(
        "update genome_dataset set clinvar_state = 'awaiting_comparison', clinvar_error = null, \
         clinvar_checked_release = case when $3 then clinvar_checked_release \
         else greatest(coalesce(clinvar_checked_release, $2), $2) end where id = $1",
    )
    .bind(ds.id)
    .bind(date)
    .bind(again)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    report.skipped = Some(clinvar_older::WAITS);
    report.again = again;
    Ok(report)
}

/// What the comparison of the findings that show ([`Apart`]) needs from the store.
async fn load_apart<'a>(
    conn: &mut PgConnection,
    ds: &DatasetRow,
    prev_date: Option<NaiveDate>,
    sites: &'a [FactSite],
    carried: &HashMap<i64, BaselineRow>,
    older: Option<&[Carried]>,
) -> Result<Apart<'a>> {
    let mut apart = Apart {
        sites,
        vcf: ds.vcf.is_some(),
        carried: carried.clone(),
        first_run: prev_date.is_none(),
        rebuild: older.is_some(),
        prev_date,
        waiting: HashMap::new(),
        next: HashMap::new(),
        told_before: Vec::new(),
        unsettled: HashSet::new(),
    };
    let (Some(older), Some(prev_date)) = (older, prev_date) else {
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
        return Ok(apart);
    };
    apart.told_before = sqlx::query_as(
        "select coalesce(e.fact_id, e.old ->> 'fact_id') as fact_id, e.variation_id, \
         e.new ->> 'significance' as significance, (e.new ->> 'stars')::smallint as stars, e.release_to, \
         (e.sensitive or e.adult_onset or e.carrier) as kept_back, \
         coalesce(e.fact_id is null and not e.old ? 'fact_id' and (e.old ? 'class' or e.created_at >= \
         coalesce((select applied_at from schema_migrations where version = 1897), 'infinity')), false) as of_no_finding, \
         e.chrom, e.pos, e.ref_allele, e.alt_allele \
         from genome_event e where e.dataset_id = $1 \
         and not exists (select 1 from genome_event_reader r where r.event_id = e.id and not r.minor) \
         order by e.release_to, e.created_at, e.id",
    )
    .bind(ds.id)
    .fetch_all(&mut *conn)
    .await?;
    // A finding withdrawn by this version was compared last before that. One that an older app withdrew may have been
    // withdrawn then: a comparison never runs before the day of its release, so one restored before that day was not.
    let unsettled: Vec<String> = sqlx::query_scalar(
        "select distinct fact_id from genome_finding_withdrawal where profile_id = $1 \
         and withdrawn_at < (select applied_at from schema_migrations where version = 1906) \
         and (restored_at is null or (restored_at at time zone 'utc')::date >= $2)",
    )
    .bind(ds.profile_id)
    .bind(prev_date)
    .fetch_all(&mut *conn)
    .await?;
    apart.unsettled.extend(unsettled);
    apart.take_older(older, prev_date);
    Ok(apart)
}

/// The place of a row as it is stored: chromosome, position and trimmed alleles.
fn site_of(c: &Carried) -> (String, i64, String, String) {
    let (reference, alt) = trim_alleles(&c.reference, &c.alt);
    (c.chrom.clone(), c.key.1, reference, alt)
}

/// The last release named no finding in a line about a record that was new to it. The release that brought the line, read
/// again as `older`, says where the record stood: that app took its first row. The line gets the finding that shows there.
/// If there is none, it stays as it is. A line from a release before that one stays too, because nothing says where its
/// record stood then.
async fn name_findings(
    conn: &mut PgConnection,
    dataset: Uuid,
    prev: NaiveDate,
    older: &[Carried],
    sites: &[FactSite],
) -> Result<()> {
    let mut seen = HashSet::new();
    let mut named: Vec<Value> = Vec::new();
    for c in older.iter().filter(|c| seen.insert(c.variation_id)) {
        let place = c.place();
        let own = sites.iter().filter(|s| !s.kept_back() && s.names(c, &place));
        if let Some(s) = own.min_by_key(|s| (s.withdrawn, !s.plp)) {
            named.push(json!({"id": c.variation_id, "fact": s.fact_id}));
        }
    }
    sqlx::query(
        "update genome_event e set fact_id = r.fact from jsonb_to_recordset($2) as r(id bigint, fact text) \
         where e.dataset_id = $1 and e.variation_id = r.id and e.release_to = $3 \
         and coalesce(e.fact_id, e.old ->> 'fact_id') is null and not (e.sensitive or e.adult_onset or e.carrier)",
    )
    .bind(dataset)
    .bind(sqlx::types::Json(&named))
    .bind(prev.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Store one event of the record `c` with its mark. `reader`: only a minor's guardians read it, or only a person of
/// age; None for everyone.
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
    (date, sha256): (NaiveDate, &str),
    ds: &DatasetRow,
    older: &Older,
) -> Result<DatasetReport> {
    let mut report = DatasetReport {
        dataset_id: ds.id,
        profile_id: ds.profile_id,
        profile: ds.slug.clone(),
        assay: ds.assay.clone(),
        skipped: None,
        again: false,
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
    // After an older app the release that it compared last is read again. Which app compared last decides that, never what
    // the file holds, so that the wait says nothing of a finding.
    let mut again: Option<(PathBuf, NaiveDate)> = None;
    if let Some(prev) = prev_date
        && clinvar_older::is_older(&mut tx, ds.id, prev).await?
    {
        let Some(path) = older.get(&prev) else {
            // no file helps a dataset that cannot be checked, or whose rows are not the ones of the file
            let again = clinvar_older::needs_file(&mut tx, ds.id).await?;
            return wait_for_older(tx, ds, report, date, again).await;
        };
        again = Some((path.clone(), prev));
    }
    let basis = if ds.vcf.is_some() { "vcf" } else { "facts_only" };
    let profile = get_profile(&mut tx, ds.profile_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("profile {}", ds.profile_id)))?;
    let aom = majority(&mut tx, ds.household_id).await?;
    let minor = profile.is_minor(today(), aom);
    let sites = fact_sites(&mut tx, ds.id).await?;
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
    type Read = (Vec<Carried>, Option<Vec<Carried>>);
    let read = blocking(move || -> Result<Result<Read>> {
        // read in place, front to back: a sealed VCF is decrypted as it is read, never copied to disk.
        // Opened here, off the runtime: a plain VCF of an older install is hashed once when it opens.
        let of_person = |rel: &Path, date: NaiveDate| -> Result<Result<Vec<Carried>>> {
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
                Ok(None) => Box::new(FactAlleles::new(fact_alleles.clone())),
                Err(e) => return Ok(Err(e)),
            };
            let mut person = Watched {
                inner: person,
                failed: false,
            };
            match carried_records(rel, &mut person) {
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
        };
        let carried = match of_person(&rel, date)? {
            Ok(carried) => carried,
            Err(e) => return Ok(Err(e)),
        };
        let Some((path, prev)) = again else {
            return Ok(Ok((carried, None)));
        };
        Ok(of_person(&path, prev)?.map(|older| (carried, Some(older))))
    })
    .await?;
    let (carried, again) = match read {
        Ok(read) => read,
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
    if let Some(rebuilt) = &again
        && !clinvar_older::fits(&mut tx, ds.id, ds.vcf.is_some(), rebuilt).await?
    {
        return wait_for_older(tx, ds, report, date, false).await;
    }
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
    let unconfirmed = matches!(ds.assay.as_str(), "chip" | "chip_imputed");
    let run = Run {
        is_current,
        minor,
        first_run,
        facts_release: facts_release.as_deref(),
        prev_date,
    };
    let mut apart = load_apart(&mut tx, ds, prev_date, &sites, &prev_carried, again.as_deref()).await?;
    // Where the release has each record. It can have one more than once.
    let mut places: HashMap<i64, Vec<Site>> = HashMap::new();
    // Each carried record in this release: the dataset's current ClinVar classification.
    let mut snapshot: Vec<SnapshotRow> = Vec::new();
    // Where each record stands by a row of the findings that show.
    let mut shown_at: Vec<Value> = Vec::new();
    // Frozen comparison baselines for records named only by withdrawn findings.
    let mut next_frozen: HashMap<i64, BaselineRow> = HashMap::new();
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
        let c = row_of_all(&rows, &naming).unwrap_or(first);
        let place: Site = c.place();
        // Always record this release's actual classification in `clinvar_carried`: of several rows, the one that
        // counts for the findings that show, so it says nothing of one that is kept back.
        let shown = apart.row_shown(&rows, &naming);
        if let Some(row) = shown.or(ds.vcf.is_some().then_some(first)) {
            let (chrom, pos, r, a) = site_of(row);
            shown_at.push(json!({"id": row.variation_id, "chrom": chrom, "pos": pos, "ref": r, "alt": a}));
        }
        let kept = shown.unwrap_or(c);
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
        let mut of_all = if !named.is_empty() && named.iter().all(|s| s.withdrawn) {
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
        // The same change for a guardian. Where the two agree, one event serves every reader.
        let of_shown = apart.compare(&run, &rows, date);
        // One change has one alert: the one that a guardian was told of stays with the person when they are of age.
        if let (Some(all), Some((_, shown))) = (&mut of_all, &of_shown) {
            all.alerted |= shown.alerted;
        }
        let same = match (&of_all, &of_shown) {
            (Some(all), Some((row, shown))) => all == shown && row.place() == place,
            (all, shown) => all.is_none() && shown.is_none(),
        };
        let told: Vec<(Option<bool>, &Carried, Told)> = if same {
            of_all.map(|t| (None, c, t)).into_iter().collect()
        } else {
            let of_shown = of_shown.map(|(row, t)| (Some(true), row, t));
            of_shown
                .into_iter()
                .chain(of_all.map(|t| (Some(false), c, t)))
                .collect()
        };
        if told.is_empty() {
            continue;
        }
        report.events += 1;
        let mut alerted: Vec<(bool, Uuid, &Told)> = Vec::new();
        for (reader, row, t) in &told {
            let event_id = store_event(&mut tx, ds, row, &site_of(row), t, &release_to, *reader).await?;
            if t.alerted {
                alerted.push((reader.is_none_or(|for_minor| for_minor == minor), event_id, t));
            }
        }
        // One change has one alert, whoever reads it. It names the event that is read now, if that one alerts, and
        // [`alert_shown`] gives each reader their own.
        alerted.sort_by_key(|(read_now, _, _)| !read_now);
        let Some((read_now, event_id, t)) = alerted.first().copied() else {
            continue;
        };
        let minor_gated = minor && (t.sensitive || t.adult_onset || t.carrier);
        let withheld = !read_now || minor_gated || (t.sensitive && !profile.genome_sensitive_ui);
        // Nothing that names the variant or the way its class moved goes into the item: a reviewer
        // may lack read:genome or read:sensitive, and the subject's switch may change later. The kind
        // stays on genome_event, read through the gated events route by event_id.
        let mut payload = json!({
            "event_id": event_id,
            "withheld": withheld,
            "unconfirmed": unconfirmed,
            "release_from": t.release_from,
            "release_to": release_to,
        });
        with_summaries(&mut payload, withheld, unconfirmed);
        // The same change seen through another dataset of this profile already has its item, open or
        // already decided: a dismissed alert is not raised again. An item whose genome file was
        // retracted no longer stands for the change. Datasets run non-chip first within one run; an
        // open chip item found by a later genome file becomes the confirmed item.
        let mut earlier =
            ownhealth_core::review_locks::lock_prior_clinvar_items(&mut tx, ds.profile_id, c.variation_id, &release_to)
                .await?;
        if !withheld && minor {
            // nor does one that ended for the guardians with the file it told them of
            let mut standing = Vec::new();
            for row in earlier {
                if !ended_for_guardians(&mut tx, row.0, &profile).await? {
                    standing.push(row);
                }
            }
            earlier = standing;
        }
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

    if let (Some(older), Some(prev)) = (&again, prev_date) {
        name_findings(&mut tx, ds.id, prev, older, &sites).await?;
    }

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
        "insert into clinvar_finding_state (dataset_id, release_date, release_sha256) values ($1, $2, $3) \
         on conflict do nothing",
    )
    .bind(ds.id)
    .bind(date)
    .bind(sha256)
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
    tx.commit().await?;
    Ok(report)
}

/// The lines that a finding of `raised` leaves to another finding, with what changes in `old`. An older app named one
/// finding in a line, the first of those at the variant. When that one is withheld from now on, a line that was told
/// stays for a finding of the same variant that shows, with its date and its alert (#600). The class of a first
/// comparison is the one of the genome file, so such a line stays only for a finding that has that class there.
///
/// A line that names no finding stays as it is: it has no class to keep, and nothing says yet whose it is.
pub(crate) async fn left_to_shown(conn: &mut PgConnection, raised: &[Uuid]) -> Result<Vec<(Uuid, Value)>> {
    if raised.is_empty() {
        return Ok(Vec::new());
    }
    type Line = (Uuid, Uuid, i64, String, sqlx::types::Json<Value>);
    let lines: Vec<Line> = sqlx::query_as(
        "select e.id, e.dataset_id, e.variation_id, f.fact_id, e.old from genome_event e join genome_finding f \
         on f.dataset_id = e.dataset_id and case when e.old ->> 'fact_id' is null \
         then jsonb_path_exists(f.fact, '$.variants[*] ? (@.clinvar_variation_id == $v)', \
         jsonb_build_object('v', e.variation_id)) else f.fact_id = e.old ->> 'fact_id' end where f.id = any($1) \
         and e.fact_id is null and not (e.sensitive or e.adult_onset or e.carrier) order by e.id",
    )
    .bind(raised)
    .fetch_all(&mut *conn)
    .await?;
    let withheld: HashSet<(Uuid, String)> =
        sqlx::query_as("select dataset_id, fact_id from genome_finding where id = any($1)")
            .bind(raised)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    let mut files: HashMap<Uuid, Vec<FactSite>> = HashMap::new();
    let mut out = Vec::new();
    for (line, dataset, vid, named, old) in lines {
        if let std::collections::hash_map::Entry::Vacant(file) = files.entry(dataset) {
            file.insert(fact_sites(&mut *conn, dataset).await?);
        }
        let sites = files.get(&dataset).map(Vec::as_slice).unwrap_or_default();
        let own: Vec<&FactSite> = sites.iter().filter(|s| s.fact_id == named).collect();
        // With more than one variant and no number, nothing says which of them the line is about. Then it stays for a
        // finding at any of them: nothing proves that it was of the withheld one alone.
        let cited = own.iter().any(|s| s.variation_id == Some(vid));
        let about = |s: &FactSite| {
            let mut own = own.iter().filter(|o| !cited || o.variation_id == Some(vid));
            own.any(|o| o.key == s.key && o.alleles == s.alleles)
        };
        let names_one = old.0.get("fact_id").is_some();
        let first = names_one && old.0.get("significance").is_none();
        let heir = sites
            .iter()
            .filter(|s| !s.kept_back() && !withheld.contains(&(dataset, s.fact_id.clone())))
            .filter(|s| s.variation_id == Some(vid) || about(s))
            .filter(|s| s.plp || !first)
            .min_by_key(|s| !s.plp);
        if let Some(heir) = heir {
            if !names_one {
                out.push((line, json!({})));
                continue;
            }
            let mut now = json!({"fact_id": heir.fact_id});
            if first {
                now["stars"] = json!(heir.stars);
            }
            out.push((line, now));
        }
    }
    Ok(out)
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

/// A ClinVar alert as a reader may have it: what it says, the file it names, its day and its state.
#[derive(Debug, Clone)]
pub struct ShownAlert {
    pub payload: Value,
    pub document_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub status: String,
    pub decided_by: Option<Uuid>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decision_reason: Option<String>,
}

impl ShownAlert {
    /// `item` as this reader has it.
    pub fn item(self, item: &ReviewItem) -> ReviewItem {
        ReviewItem {
            payload: self.payload,
            document_id: self.document_id,
            created_at: self.created_at,
            status: self.status,
            decided_by: self.decided_by,
            decided_at: self.decided_at,
            decision_reason: self.decision_reason,
            ..item.clone()
        }
    }
}

/// The change an alert tells of.
#[derive(Debug, Clone, sqlx::FromRow)]
struct AlertEvent {
    id: Uuid,
    sensitive: bool,
    unconfirmed: bool,
    release_from: Option<String>,
    release_to: String,
    document_id: Option<Uuid>,
    created_at: DateTime<Utc>,
}

/// A change that an alert can tell a minor's guardians of, and what became of its file.
#[derive(Debug, Clone, sqlx::FromRow)]
struct GuardianEvent {
    #[sqlx(flatten)]
    event: AlertEvent,
    /// a newer file of the same sample took its place
    superseded_at: Option<DateTime<Utc>>,
    /// the first retraction of its file after the change, and who did it
    retracted_at: Option<DateTime<Utc>>,
    retracted_by: Option<Uuid>,
    /// the file is retracted now
    retracted: bool,
}

impl GuardianEvent {
    fn order(&self) -> (bool, DateTime<Utc>, Uuid) {
        (self.event.unconfirmed, self.event.created_at, self.event.id)
    }
}

/// A time in which an alert was closed by a person, from the decision until it was opened again.
type Closed = (DateTime<Utc>, Option<DateTime<Utc>>);

/// The change of `events` that the alert raised at `raised` tells a guardian of: the last file it stood for. While it is
/// `closed`, it stays with its file. The alert starts at the first change that shows, and moves on as an alert of these
/// changes alone does ([`hand_over_alerts`]): to a genome file found after a chip while it is open, and to another
/// current file when its own is retracted. If there is none, it ended with that file.
///
/// Only changes that show are in `events`, so nothing here tells whether another one is kept back.
fn told_to_guardians(events: &[GuardianEvent], raised: DateTime<Utc>, closed: &[Closed]) -> Option<&GuardianEvent> {
    let open = |t: DateTime<Utc>| !closed.iter().any(|(from, to)| *from <= t && to.is_none_or(|to| t < to));
    // an earlier change that shows had an alert of its own, which ended
    let mut at = events
        .iter()
        .filter(|e| e.event.created_at >= raised)
        .min_by_key(|e| (e.event.created_at, e.event.id))?;
    let mut since = at.event.created_at;
    loop {
        let end = at.retracted_at;
        let before_end = |t: DateTime<Utc>| end.is_none_or(|end| t < end);
        if at.event.unconfirmed
            && let Some(confirmed) = events
                .iter()
                .filter(|e| !e.event.unconfirmed && e.event.created_at > since)
                .filter(|e| before_end(e.event.created_at) && open(e.event.created_at))
                .min_by_key(|e| e.order())
        {
            (at, since) = (confirmed, confirmed.event.created_at);
            continue;
        }
        let Some(end) = end.filter(|end| open(*end)) else {
            return Some(at);
        };
        let stands = |t: Option<DateTime<Utc>>| t.is_none_or(|t| t > end);
        let next = events
            .iter()
            .filter(|e| e.event.created_at < end && stands(e.superseded_at) && stands(e.retracted_at))
            .min_by_key(|e| e.order());
        match next {
            Some(next) => (at, since) = (next, end),
            None => return Some(at),
        }
    }
}

/// The changes that `item` can tell a minor's guardians of: those of its variant and release in every file of the
/// person, as far as they show. [`told_to_guardians`] says which one it is.
async fn guardian_events(conn: &mut PgConnection, item: &ReviewItem, person: Uuid) -> Result<Vec<GuardianEvent>> {
    // The one change first (`offset 0`), then who reads it: without that, tables without statistics have the planner
    // ask it of every event of the person. The log says when a file was retracted, to the instant and by whom.
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select o.id, o.sensitive, o.unconfirmed, o.release_from, o.release_to, o.document_id, o.created_at, \
         o.superseded_at, r.ts as retracted_at, r.actor_id as retracted_by, \
         exists (select 1 from document doc where doc.id = o.document_id and doc.status = 'retracted') as retracted \
         from (select o.*, d.assay in ('chip', 'chip_imputed') as unconfirmed, d.document_id, d.superseded_at \
         from genome_event e join genome_event o on o.profile_id = e.profile_id and o.variation_id = e.variation_id \
         and o.release_to = e.release_to join genome_dataset d on d.id = o.dataset_id \
         where e.id = $1 and e.profile_id = $2 and (o.id = e.id or o.alerted) \
         and not (o.sensitive or o.adult_onset or o.carrier) offset 0) o \
         left join lateral (select a.ts, a.actor_id from audit_event a where a.profile_id = o.profile_id \
         and a.tool = 'POST /api/documents/{{id}}/retract' and a.ts >= o.created_at \
         and a.resource_ids = array[o.document_id::text] order by a.ts limit 1) r on true \
         where not {}",
        other_reader_sql("o", true)
    )))
    .bind(item.ref_id)
    .bind(person)
    .fetch_all(conn)
    .await?)
}

/// When a person had closed `item`. The log has each time that it was rejected and opened again. The item itself has the
/// decision that stands.
async fn closed_times(conn: &mut PgConnection, item: &ReviewItem, person: Uuid) -> Result<Vec<Closed>> {
    let logged: Vec<(DateTime<Utc>, bool)> = sqlx::query_as(
        "select ts, action = 'review_reject' from audit_event where profile_id = $1 and ts >= $2 and tool = 'review' \
         and action in ('review_reject', 'review_reopen') and resource_ids = array[$3::text] order by ts, id",
    )
    .bind(person)
    .bind(item.created_at)
    .bind(item.id.to_string())
    .fetch_all(conn)
    .await?;
    let mut closed: Vec<Closed> = Vec::new();
    for (at, rejected) in logged {
        match closed.last_mut() {
            Some((_, to @ None)) if !rejected => *to = Some(at),
            _ if rejected => closed.push((at, None)),
            _ => {}
        }
    }
    if item.status != "open" {
        closed.extend(item.decided_at.map(|at| (at, None)));
    }
    Ok(closed)
}

/// The change that `item` tells a guardian of: its own if that one shows, else the one an alert of the changes that show
/// would tell of. None if there is none, so the alert does not show.
async fn guardian_event(conn: &mut PgConnection, item: &ReviewItem, person: Uuid) -> Result<Option<GuardianEvent>> {
    let mut events = guardian_events(&mut *conn, item, person).await?;
    // A file is retracted, and no log says when: nothing says how its alert ended, so one that is open or that ended
    // with the file does not tell of it. One that a person decided stands as it is.
    let unlogged = |e: &GuardianEvent| e.retracted && e.retracted_at.is_none();
    if item.status == "open" {
        events.retain(|e| !unlogged(e));
    } else if item.decision_reason.as_deref() == Some(RETRACTED)
        && events.iter().any(|e| Some(e.event.id) == item.ref_id && unlogged(e))
    {
        return Ok(None);
    }
    if let Some(own) = events.iter().position(|e| Some(e.event.id) == item.ref_id) {
        return Ok(Some(events.swap_remove(own)));
    }
    // with one change there is no other file to go on to
    let closed = if events.len() > 1 {
        closed_times(&mut *conn, item, person).await?
    } else {
        Vec::new()
    };
    Ok(told_to_guardians(&events, item.created_at, &closed).cloned())
}

/// Whether the alert `item` ended for the guardians of this minor, because the file it told them of was retracted. It can
/// be on file as open, for a change that is kept back. It stays ended when the same file is uploaded again.
async fn ended_for_guardians(conn: &mut PgConnection, item: Uuid, person: &Profile) -> Result<bool> {
    let Some(item) = get_item(&mut *conn, item).await? else {
        return Ok(true);
    };
    let told = guardian_event(&mut *conn, &item, person.id).await?;
    Ok(told.is_some_and(|told| told.retracted || told.retracted_at.is_some()))
}

/// A ClinVar alert as a reader of `profile` may have it, or None when the alert does not
/// show. For a minor, an alert about a change the minor rule keeps back would say that a result is hidden
/// (#561), so it does not show: not in a list, a count or a decision. This is decided on each read and
/// nothing stored changes, so the alert shows once the person is of age. It also shows when another
/// current file of the person has the same change and the rule lets that one show, as the list of changes
/// does; no second alert is raised for it. It then tells of that change alone: its id, releases, words, file and
/// day, whatever the stored alert says. When that file is retracted the alert ended with it for the guardians, also if it
/// is on file as open for a change that is kept back ([`ShownAlert::status`]). A change that reads in two ways ([`other_reader_sql`]) has one alert: it tells
/// of the event this reader has, and does not show if that one raises none. Any other alert of an adult shows.
pub async fn alert_shown(conn: &mut PgConnection, item: &ReviewItem, profile: &Profile) -> Result<Option<ShownAlert>> {
    let as_raised = |payload: Value| ShownAlert {
        payload,
        document_id: item.document_id,
        created_at: item.created_at,
        status: item.status.clone(),
        decided_by: item.decided_by,
        decided_at: item.decided_at,
        decision_reason: item.decision_reason.clone(),
    };
    let aom = majority(&mut *conn, profile.household_id).await?;
    let minor = profile.is_minor(today(), aom);
    let mut ended = None;
    let mut of_other_reader = false;
    let event: Option<AlertEvent> = if minor {
        let told = guardian_event(&mut *conn, item, profile.id).await?;
        if let Some(told) = &told {
            ended = told.retracted_at.map(|at| (at, told.retracted_by));
        }
        told.map(|told| told.event)
    } else {
        of_other_reader = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select exists (select 1 from genome_event e where e.id = $1 and {})",
            other_reader_sql("e", false)
        )))
        .bind(item.ref_id)
        .fetch_one(&mut *conn)
        .await?;
        if !of_other_reader && item.payload["withheld"] != true {
            return Ok(Some(as_raised(item.payload.clone())));
        }
        // The one change first (`offset 0`), then who reads it, as in [`guardian_events`].
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select o.id, o.sensitive, o.unconfirmed, o.release_from, o.release_to, o.document_id, o.created_at from ( \
             select o.*, d.assay in ('chip', 'chip_imputed') as unconfirmed, d.document_id, o.id = e.id as own, \
             o.dataset_id = e.dataset_id as same_file from genome_event e \
             join genome_event o on o.profile_id = e.profile_id and o.variation_id = e.variation_id \
             and o.release_to = e.release_to join genome_dataset d on d.id = o.dataset_id \
             where e.id = $1 and e.profile_id = $2 and (o.id = e.id or (o.alerted and (o.dataset_id = e.dataset_id \
             or (d.status = 'current' and not exists (select 1 from document doc where doc.id = d.document_id \
             and doc.status = 'retracted'))))) offset 0) o where not {} \
             order by o.own desc, o.same_file desc, o.unconfirmed, o.created_at, o.id limit 1",
            other_reader_sql("o", false)
        )))
        .bind(item.ref_id)
        .bind(profile.id)
        .fetch_optional(&mut *conn)
        .await?
    };
    let mut payload = item.payload.clone();
    let Some(event) = event else {
        return Ok((!minor && !of_other_reader).then(|| as_raised(payload)));
    };
    // An alert that shows another event than its own tells nothing of its own: this reader does not have it. A minor's
    // alert is always put together here, so the words and the order of its fields do not say which one it is.
    if minor || item.ref_id != Some(event.id) {
        let withheld = event.sensitive && !profile.genome_sensitive_ui;
        let mut payload = json!({
            "event_id": event.id,
            "withheld": withheld,
            "unconfirmed": event.unconfirmed,
            "release_from": event.release_from,
            "release_to": event.release_to,
        });
        with_summaries(&mut payload, withheld, event.unconfirmed);
        let shown = ShownAlert {
            document_id: event.document_id,
            created_at: event.created_at,
            ..as_raised(payload)
        };
        return Ok(Some(with_end(shown, ended)));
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
    Ok(Some(as_raised(payload)))
}

/// The alert `shown` after the file it tells of was retracted at `ended`, by a person. What a guardian decided before
/// that stands. Otherwise the retraction closed it, also when the stored alert goes on for a change that is kept back.
fn with_end(mut shown: ShownAlert, ended: Option<(DateTime<Utc>, Option<Uuid>)>) -> ShownAlert {
    let Some((at, by)) = ended else { return shown };
    if shown.status != "open" && shown.decided_at.is_some_and(|decided| decided < at) {
        return shown;
    }
    shown.status = "dismissed".into();
    shown.decided_by = by;
    shown.decided_at = Some(at);
    shown.decision_reason = Some(RETRACTED.into());
    shown
}

/// Before a genome file is retracted: each open ClinVar alert raised through that file moves to the
/// alerted event of the same change (same profile, VariationID and release) in another current
/// dataset of the person whose file stands, a genome file before a chip, then the oldest. For a minor, a change
/// that shows comes before one that is kept back, so the alert moves to the change that [`alert_shown`] tells of.
/// An alert that ended for the guardians never moves to a change that shows: that one has an alert of its own.
/// The alert keeps standing while a file still shows the change. If only a change that is kept back is left, the
/// guardians read that the alert ended here, and it stands on for the day the person is of age. Returns the items moved; the caller dismisses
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
        let standing = match (&profile, get_item(&mut *conn, item).await?) {
            (Some(profile), Some(item)) if minor => {
                stands_for_guardians(&mut *conn, &item, profile.id, document_id).await?
            }
            _ => None,
        };
        let other: Option<(Uuid, String, Option<Uuid>, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select g2.id, d2.assay, d2.document_id, g2.release_from from review_item r join genome_event g on g.id = r.ref_id \
             join genome_event g2 on g2.profile_id = g.profile_id and g2.variation_id = g.variation_id \
             and g2.release_to = g.release_to and g2.alerted and g2.id <> g.id \
             join genome_dataset d2 on d2.id = g2.dataset_id \
             where r.id = $1 and (g2.id = $4 or $4 is null and d2.status = 'current' \
             and (not $3 or g2.sensitive or g2.adult_onset or g2.carrier)) \
             and d2.document_id is distinct from $2 and not exists (select 1 from document doc where doc.id = d2.document_id and doc.status = 'retracted') \
             order by {}, $3 and (g2.sensitive or g2.adult_onset or g2.carrier), \
             d2.assay in ('chip', 'chip_imputed'), g2.created_at, g2.id limit 1",
            other_reader_sql("g2", minor)
        )))
        .bind(item)
        .bind(document_id)
        .bind(minor)
        .bind(standing)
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

/// The change in another file that `item` goes on telling the guardians of when `document` is retracted, or None.
async fn stands_for_guardians(
    conn: &mut PgConnection,
    item: &ReviewItem,
    person: Uuid,
    document: Uuid,
) -> Result<Option<Uuid>> {
    let now: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *conn).await?;
    let mut events = guardian_events(&mut *conn, item, person).await?;
    events.retain(|e| !e.retracted || e.retracted_at.is_some());
    for e in &mut events {
        if e.event.document_id == Some(document) {
            e.retracted_at = e.retracted_at.or(Some(now));
        }
    }
    let closed = closed_times(&mut *conn, item, person).await?;
    let told = told_to_guardians(&events, item.created_at, &closed);
    Ok(told
        .filter(|told| told.retracted_at.is_none())
        .map(|told| told.event.id))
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
    /// The release has the record with another class too.
    conflicting: bool,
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
         c.release_date, c.gene, c.chrom, c.pos, c.ref_allele, c.alt_allele, c.conflicting from clinvar_carried c \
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

    /// What a stored alert does, one step after another: raised for the first change, moved to a genome file found after a
    /// chip, handed over or closed when its file is retracted. `told_to_guardians` finds the same from the changes alone.
    /// The alert can also be older than its first change that shows: it was raised for one that is kept back.
    #[test]
    fn the_guardians_alert_goes_where_an_alert_of_the_same_changes_goes() {
        let day = |n: i64| DateTime::from_timestamp(n * 86_400, 0).unwrap_or_default();
        let mut seed: u64 = 597;
        let mut dice = |sides: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % sides
        };
        let (mut moved, mut ended, mut second, mut stayed) = (0, 0, 0, 0);
        for _ in 0..20_000 {
            // each file has its change on one day, and can be replaced and retracted later; no two things on one day
            let mut free: Vec<i64> = (1..=16).collect();
            let mut some_day = |after: i64, dice: &mut dyn FnMut(u64) -> u64| {
                let later: Vec<usize> = (0..free.len()).filter(|i| free[*i] > after).collect();
                let at = later.get(usize::try_from(dice(later.len().max(1) as u64)).unwrap_or(0))?;
                Some(free.remove(*at))
            };
            let mut events = Vec::new();
            for n in 0..=dice(4) {
                let Some(created) = some_day(0, &mut dice) else {
                    continue;
                };
                let mut later = |of: u64| (dice(of) > 0).then(|| some_day(created, &mut dice)).flatten().map(day);
                let (superseded_at, retracted_at) = (later(2), later(4));
                events.push(GuardianEvent {
                    event: AlertEvent {
                        id: Uuid::from_u128(u128::from(n)),
                        sensitive: false,
                        unconfirmed: dice(3) == 0,
                        release_from: None,
                        release_to: String::new(),
                        document_id: None,
                        created_at: day(created),
                    },
                    superseded_at,
                    retracted_at,
                    retracted_by: None,
                    retracted: retracted_at.is_some(),
                });
            }
            // the first alert can be rejected in the evening of one day and opened again in the evening of a later one
            let evening = |n: i64| day(n) + chrono::TimeDelta::hours(12);
            let from = i64::try_from(1 + dice(30)).unwrap_or(0);
            let to = from + i64::try_from(1 + dice(6)).unwrap_or(0);
            let mut closed: Vec<Closed> = Vec::new();
            // (the day before which it can have been raised, the day it was raised, its change, open)
            let mut alerts: Vec<(DateTime<Utc>, DateTime<Utc>, usize, bool)> = Vec::new();
            for number in 1..=16 {
                let today = day(number);
                if !closed.is_empty() && number == to + 1 {
                    alerts[0].3 = true;
                    closed[0].1 = Some(evening(to));
                }
                if number == from + 1 && alerts.first().is_some_and(|a| a.3) {
                    alerts[0].3 = false;
                    closed.push((evening(from), None));
                }
                for (n, e) in events.iter().enumerate() {
                    let gone = |n: usize| events[n].retracted_at.is_some_and(|t| t <= today);
                    if e.event.created_at == today {
                        let prior: Vec<usize> = (0..alerts.len()).filter(|a| !gone(alerts[*a].2)).collect();
                        if prior.is_empty() {
                            let last = alerts.iter().filter_map(|a| events[a.2].retracted_at).max();
                            alerts.push((last.unwrap_or(day(0)), today, n, true));
                        } else if prior.iter().all(|a| events[alerts[*a].2].event.unconfirmed)
                            && !e.event.unconfirmed
                            && let Some(open) = prior.iter().find(|a| alerts[**a].3)
                        {
                            alerts[*open].2 = n;
                            moved += 1;
                        }
                    }
                    if e.retracted_at == Some(today) {
                        stayed += usize::from(alerts.first().is_some_and(|a| a.2 == n && !a.3) && !closed.is_empty());
                        for alert in alerts.iter_mut().filter(|a| a.2 == n && a.3) {
                            let next = events.iter().enumerate().filter(|(n, o)| {
                                o.event.created_at < today && !gone(*n) && o.superseded_at.is_none_or(|t| t > today)
                            });
                            match next.min_by_key(|(_, o)| o.order()) {
                                Some((next, _)) => (alert.2, moved) = (next, moved + 1),
                                None => (alert.3, ended) = (false, ended + 1),
                            }
                        }
                    }
                }
            }
            second += usize::from(alerts.len() > 1);
            for (n, (after, raised, change, _)) in alerts.iter().enumerate() {
                let closed = if n == 0 { closed.as_slice() } else { &[] };
                for raised in [*after, *raised] {
                    let told = told_to_guardians(&events, raised, closed).map(|e| e.event.id);
                    assert_eq!(
                        told,
                        Some(events[*change].event.id),
                        "raised {raised}, closed {closed:?}: {events:#?}"
                    );
                }
            }
        }
        assert!(
            moved > 1000 && ended > 1000 && second > 100 && stayed > 100,
            "{moved} {ended} {second} {stayed}"
        );
    }
}
