//! OwnHealth's own sensitive gene list (genomics.md 7), applied on top of the producer's tag
//! (`genome/sensitive.py`). APOE, the ACMG SF cancer and cardiovascular genes, HTT and other
//! predictive repeat loci, as padded GRCh38 spans so a raw lookup (rs429358 for APOE) cannot bypass
//! the opt-in. The carrier-panel spans sit beside them for the minor rule. Both lists are fixed.

use std::collections::BTreeSet;
use std::sync::LazyLock;

pub const SPAN_PAD_BP: i64 = 2_000;

const SENSITIVE_TSV: &str = include_str!("../../../../data/genome/sensitive_genes.tsv");
const CARRIER_TSV: &str = include_str!("../../../../data/genome/carrier_genes.tsv");
const PGX_SITES_TSV: &str = include_str!("../../../../data/genome/pgx_sites.tsv");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneSpan {
    pub gene: String,
    pub chrom: String,
    /// 1-based, closed, padded.
    pub start: i64,
    pub end: i64,
    pub group: String,
}

/// gene, chrom, start, end[, group, ...] rows of a data file; `group` overrides the fifth column.
fn load(text: &str, group: Option<&str>) -> Vec<GeneSpan> {
    let mut rows = Vec::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') || line.starts_with("gene\t") {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let (Some(gene), Some(chrom), Some(start), Some(end)) = (cols.first(), cols.get(1), cols.get(2), cols.get(3))
        else {
            continue;
        };
        let (Ok(start), Ok(end)) = (start.trim().parse::<i64>(), end.trim().parse::<i64>()) else {
            continue;
        };
        let span_group = group.or(cols.get(4).copied()).unwrap_or_default();
        rows.push(GeneSpan {
            gene: (*gene).to_string(),
            chrom: (*chrom).to_string(),
            start: (start - SPAN_PAD_BP).max(1),
            end: end + SPAN_PAD_BP,
            group: span_group.to_string(),
        });
    }
    rows
}

static SPANS: LazyLock<Vec<GeneSpan>> = LazyLock::new(|| load(SENSITIVE_TSV, None));
static CARRIER_SPANS: LazyLock<Vec<GeneSpan>> = LazyLock::new(|| load(CARRIER_TSV, Some("carrier")));
static SENSITIVE_GENES: LazyLock<BTreeSet<String>> =
    LazyLock::new(|| SPANS.iter().map(|s| s.gene.to_uppercase()).collect());

static CARRIER_GENES: LazyLock<BTreeSet<String>> =
    LazyLock::new(|| CARRIER_SPANS.iter().map(|s| s.gene.to_uppercase()).collect());

pub fn sensitive_genes() -> &'static BTreeSet<String> {
    &SENSITIVE_GENES
}

/// The ACMG SF genes of the list (its `acmg_sf_*` rows): the ClinVar diff alerts on any change in one.
pub fn acmg_sf_genes() -> BTreeSet<String> {
    SPANS
        .iter()
        .filter(|s| s.group.starts_with("acmg_sf_"))
        .map(|s| s.gene.to_uppercase())
        .collect()
}

pub fn is_sensitive_gene(gene: Option<&str>) -> bool {
    gene.is_some_and(|g| !g.is_empty() && SENSITIVE_GENES.contains(&g.trim().to_uppercase()))
}

pub fn is_carrier_gene(gene: Option<&str>) -> bool {
    gene.is_some_and(|g| CARRIER_GENES.contains(&g.trim().to_uppercase()))
}

/// The primary GRCh38 sequences and their other names, including the accession *versions* for this assembly.
/// https://www.ncbi.nlm.nih.gov/grc/human/data?asm=GRCh38.p14
const CHROMS: [(&str, &[&str]); 25] = [
    ("1", &["NC_000001.11", "CM000663.2"]),
    ("2", &["NC_000002.12", "CM000664.2"]),
    ("3", &["NC_000003.12", "CM000665.2"]),
    ("4", &["NC_000004.12", "CM000666.2"]),
    ("5", &["NC_000005.10", "CM000667.2"]),
    ("6", &["NC_000006.12", "CM000668.2"]),
    ("7", &["NC_000007.14", "CM000669.2"]),
    ("8", &["NC_000008.11", "CM000670.2"]),
    ("9", &["NC_000009.12", "CM000671.2"]),
    ("10", &["NC_000010.11", "CM000672.2"]),
    ("11", &["NC_000011.10", "CM000673.2"]),
    ("12", &["NC_000012.12", "CM000674.2"]),
    ("13", &["NC_000013.11", "CM000675.2"]),
    ("14", &["NC_000014.9", "CM000676.2"]),
    ("15", &["NC_000015.10", "CM000677.2"]),
    ("16", &["NC_000016.10", "CM000678.2"]),
    ("17", &["NC_000017.11", "CM000679.2"]),
    ("18", &["NC_000018.10", "CM000680.2"]),
    ("19", &["NC_000019.10", "CM000681.2"]),
    ("20", &["NC_000020.11", "CM000682.2"]),
    ("21", &["NC_000021.9", "CM000683.2"]),
    ("22", &["NC_000022.11", "CM000684.2"]),
    ("X", &["23", "25", "NC_000023.11", "CM000685.2"]),
    ("Y", &["24", "NC_000024.10", "CM000686.2"]),
    ("M", &["MT", "26", "NC_012920.1"]),
];

/// `chr1` to `chr22`, `chrX`, `chrY` or `chrM` for any name in [`CHROMS`]. None for any other contig.
pub fn norm_chrom(chrom: &str) -> Option<String> {
    // Bound the original name before stripping padding so every reader can hold it in full.
    if chrom.len() > 256 {
        return None;
    }
    let upper = chrom.trim().to_ascii_uppercase();
    let bare = upper.strip_prefix("CHR").unwrap_or(&upper);
    let name = if bare.bytes().all(|b| b.is_ascii_digit()) {
        bare.trim_start_matches('0')
    } else {
        bare
    };
    CHROMS
        .iter()
        .find(|(c, names)| *c == name || names.contains(&name))
        .map(|(c, _)| format!("chr{c}"))
}

/// [`CHROMS`] as a JSON object, each other name to its chromosome.
static CHROM_NAMES: LazyLock<String> = LazyLock::new(|| {
    let names = CHROMS.iter().flat_map(|(c, names)| names.iter().map(|n| (*n, *c)));
    serde_json::json!(names.collect::<std::collections::BTreeMap<_, _>>()).to_string()
});

/// SQL for the name [`norm_chrom`] gives the text `expr`, without its `chr`. A name it does not know stays as it
/// is, in capitals.
pub fn norm_chrom_sql(expr: &str) -> String {
    let bare = format!("regexp_replace(regexp_replace(upper(btrim({expr})), '^CHR', ''), '^0+([0-9]+)$', '\\1')");
    let _ = &*CHROM_NAMES;
    format!("case when {bare} = 'MT' then 'M' else {bare} end")
}

fn overlapping(spans: &'static [GeneSpan], chrom: &str, start: i64, end: i64) -> Vec<&'static GeneSpan> {
    let Some(c) = norm_chrom(chrom) else {
        return Vec::new();
    };
    spans
        .iter()
        .filter(|s| s.chrom == c && s.start <= end && s.end >= start)
        .collect()
}

pub fn spans_overlapping(chrom: &str, start: i64, end: i64) -> Vec<&'static GeneSpan> {
    overlapping(&SPANS, chrom, start, end)
}

/// The carrier-panel genes: carrier facts sit inside them (importer rule 9), and a minor's raw
/// lookups inside them are withheld (genomics.md 7).
pub fn carrier_spans_overlapping(chrom: &str, start: i64, end: i64) -> Vec<&'static GeneSpan> {
    overlapping(&CARRIER_SPANS, chrom, start, end)
}

/// A catalogued drug-response site (`data/genome/pgx_sites.tsv`): one GRCh38 base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgxSite {
    pub gene: String,
    pub rsid: Option<String>,
    pub chrom: String,
    pub pos: i64,
    pub reference: String,
    pub alts: Vec<String>,
}

static PGX_SITES: LazyLock<Vec<PgxSite>> = LazyLock::new(|| {
    PGX_SITES_TSV
        .lines()
        .filter(|l| !l.starts_with('#') && !l.starts_with("gene\t"))
        .filter_map(|l| {
            let [gene, rsid, chrom, pos, reference, alts] = l.split('\t').collect::<Vec<_>>()[..] else {
                return None;
            };
            Some(PgxSite {
                gene: gene.to_string(),
                rsid: (rsid != ".").then(|| rsid.to_string()),
                chrom: chrom.to_string(),
                pos: pos.parse().ok()?,
                reference: reference.to_string(),
                alts: alts.split(',').map(str::to_string).collect(),
            })
        })
        .collect()
});

/// The catalogued site at a position. The list is fixed: it never depends on a person's files.
pub fn pgx_site_at(chrom: &str, pos: i64) -> Option<&'static PgxSite> {
    let c = norm_chrom(chrom)?;
    PGX_SITES.iter().find(|s| s.pos == pos && s.chrom == c)
}

pub fn pgx_site_by_rsid(rsid: &str) -> Option<&'static PgxSite> {
    PGX_SITES.iter().find(|s| s.rsid.as_deref() == Some(rsid))
}

pub fn sensitive_gene_at(chrom: &str, pos: i64) -> Option<&'static str> {
    spans_overlapping(chrom, pos, pos).first().map(|s| s.gene.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_load_and_pad() {
        assert!(is_sensitive_gene(Some("apoe ")) && is_sensitive_gene(Some("BRCA1")));
        assert!(!is_sensitive_gene(Some("CYP2C19")) && !is_sensitive_gene(None) && !is_sensitive_gene(Some("")));
        assert_eq!(sensitive_gene_at("19", 44908684), Some("APOE"));
        assert!(!carrier_spans_overlapping("chr7", 117559590, 117559590).is_empty());
        assert!(CARRIER_SPANS.len() > 3000);
    }

    /// Every row loads, and each site needs its place on the list and may have it: the 10 kb flank of a
    /// carrier-panel gene covers it, no carrier-panel gene holds it and no sensitive gene is within 100 kb.
    #[test]
    fn pgx_sites_lie_only_in_a_carrier_flank() {
        use crate::lookup::{FLANK_BP, MINOR_CARRIER_FLANK_BP as CARRIER};
        assert_eq!(PGX_SITES.len(), 18);
        for s in PGX_SITES.iter() {
            assert_eq!(pgx_site_at(&s.chrom, s.pos), Some(s));
            assert!(s.reference.len() == 1 && s.alts.iter().all(|a| a.len() == 1), "{s:?}");
            assert!(carrier_spans_overlapping(&s.chrom, s.pos, s.pos).is_empty(), "{s:?}");
            assert!(
                !carrier_spans_overlapping(&s.chrom, s.pos - CARRIER, s.pos + CARRIER).is_empty(),
                "{s:?}"
            );
            assert!(
                spans_overlapping(&s.chrom, s.pos - FLANK_BP, s.pos + FLANK_BP).is_empty(),
                "{s:?}"
            );
        }
        assert_eq!(pgx_site_by_rsid("rs1142345"), pgx_site_at("6", 18_130_687));
        assert!(pgx_site_at("chr6", 18_130_688).is_none());
    }

    #[test]
    fn chrom_names() {
        assert_eq!(norm_chrom("chr7").as_deref(), Some("chr7"));
        assert_eq!(norm_chrom("x").as_deref(), Some("chrX"));
        assert_eq!(norm_chrom("23").as_deref(), Some("chrX"));
        assert_eq!(norm_chrom("MT").as_deref(), Some("chrM"));
        assert_eq!(norm_chrom("ChrM").as_deref(), Some("chrM"));
        assert_eq!(norm_chrom("07").as_deref(), Some("chr7"));
        assert_eq!(norm_chrom("chr007").as_deref(), Some("chr7"));
        assert_eq!(norm_chrom("023").as_deref(), Some("chrX"));
    }
}
