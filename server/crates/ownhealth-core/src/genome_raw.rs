//! Raw genome data that OwnHealth does not read: consumer DNA chip files (23andMe, AncestryDNA,
//! MyHeritage, FamilyTreeDNA, LivingDNA), sequencing reads and alignments (FASTQ, BAM, CRAM, SAM, ORA)
//! and a plain-text VCF. OwnHealth runs no genome engine (docs/design/genomics.md 1): OwnGenome turns
//! these into the `genome-facts.json` OwnHealth imports. The upload sniff names them so the refusal can
//! say what the file is and what to run, instead of "not a PDF, image, …".

use std::sync::LazyLock;

use regex::Regex;

/// A consumer DNA chip's raw genotype file, plain or inside the vendor's ZIP.
pub const CHIP: &str = "genome_chip";
/// Sequencing reads or alignments.
pub const READS: &str = "genome_reads";
/// A VCF that is not bgzipped (OwnHealth reads a VCF only bgzipped, with its .tbi, beside a facts file).
pub const VCF_TEXT: &str = "genome_vcf_text";

const OWNGENOME: &str = "https://github.com/GeiserX/OwnGenome";
const CHIP_GUIDE: &str = "https://github.com/GeiserX/OwnGenome/blob/main/docs/chip-data-guide.md";
const IMPORT_GUIDE: &str = "https://github.com/GeiserX/OwnGenome/blob/main/docs/ownhealth.md";

/// File names of reads and alignments; a compressed FASTQ would otherwise read as a gzipped VCF.
const READ_SUFFIXES: [&str; 12] = [
    ".bam",
    ".bai",
    ".cram",
    ".crai",
    ".sam",
    ".ora",
    ".fastq",
    ".fq",
    ".fastq.gz",
    ".fq.gz",
    ".fastq.bz2",
    ".fq.bz2",
];

/// The comment of a vendor's chip export names the vendor.
const VENDOR_WORDS: [&str; 7] = [
    "23andme",
    "ancestrydna",
    "myheritage",
    "familytreedna",
    "family tree dna",
    "livingdna",
    "living dna",
];

/// A header row of a chip export, lower case, quotes and the leading `#` removed.
const HEADER_ROWS: [&str; 5] = [
    "rsid\tchromosome\tposition\tgenotype",
    "rsid\tchromosome\tposition\tallele1\tallele2",
    "rsid,chromosome,position,result",
    "rsid\tchromosome\tposition\tresult",
    "rsid,chromosome,position,allele1,allele2",
];

/// A genotype row: an rsID (or a vendor's internal `i` id), a chromosome, a position.
static CHIP_ROW: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r#"(?i)^"?(rs|i)\d+"?\s*[\t,]\s*"?(\d{1,2}|x|y|xy|mt|m)"?\s*[\t,]\s*"?\d+"?\s*[\t,]"#)
        .expect("a constant regex compiles")
});

/// Reads or alignments, by name or by the CRAM magic.
pub fn reads_kind(lower_name: &str, head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"CRAM") || READ_SUFFIXES.iter().any(|s| lower_name.ends_with(s)) {
        return Some(READS);
    }
    None
}

/// A plain-text VCF: its first line names the format.
pub fn is_vcf_text(head: &[u8]) -> bool {
    head.strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(head)
        .starts_with(b"##fileformat=VCF")
}

/// A consumer chip export: a chip header row, three genotype rows, or a vendor comment with at least
/// one genotype row, among the first lines. A vendor's name alone proves nothing: a notes file headed
/// `# MyHeritage report` is a person's notes, not an export. Only the first block of the file is read.
pub fn is_chip_text(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head));
    let mut rows = 0;
    let mut vendor = false;
    for line in text.lines().take(60) {
        let line = line.trim();
        let lower = line.to_lowercase();
        if lower.starts_with('#') && VENDOR_WORDS.iter().any(|w| lower.contains(w)) {
            vendor = true;
            if rows > 0 {
                return true;
            }
            continue;
        }
        let bare: String = lower
            .trim_start_matches('#')
            .trim()
            .chars()
            .filter(|c| *c != '"')
            .collect();
        if HEADER_ROWS.contains(&bare.as_str()) {
            return true;
        }
        if CHIP_ROW.is_match(line) {
            rows += 1;
            if rows >= 3 || vendor {
                return true;
            }
        }
    }
    false
}

/// Why an upload of this raw-genome kind is refused, and what to do instead; None for another kind.
pub fn refusal(kind: &str) -> Option<String> {
    Some(match kind {
        CHIP => format!(
            "a raw DNA chip file (23andMe, AncestryDNA, MyHeritage or similar). OwnHealth does not analyse raw \
             genome data. Run OwnGenome on it ({CHIP_GUIDE}), then upload the facts/<sample>_genome_facts.json \
             it writes ({IMPORT_GUIDE})"
        ),
        READS => format!(
            "sequencing reads or alignments (FASTQ, BAM, CRAM). OwnHealth does not analyse raw genome data. Run \
             OwnGenome on them ({OWNGENOME}), then upload facts/<sample>_genome_facts.json with \
             vcf/<sample>.vcf.gz and its .tbi ({IMPORT_GUIDE})"
        ),
        VCF_TEXT => format!(
            "a VCF that is not bgzipped. OwnHealth reads a VCF only beside the genome-facts.json OwnGenome \
             writes for it. Run OwnGenome on this VCF ({OWNGENOME}), then upload facts/<sample>_genome_facts.json \
             with vcf/<sample>.vcf.gz and its .tbi ({IMPORT_GUIDE})"
        ),
        _ => return None,
    })
}

/// The refusal of a bgzipped VCF or an index sent without a facts file.
pub fn lone_vcf_refusal() -> String {
    format!(
        "a VCF or index on its own. OwnHealth reads a VCF only beside the genome-facts.json OwnGenome writes for \
         it: upload them together. With no facts file yet, run OwnGenome on the VCF first ({OWNGENOME}; \
         {IMPORT_GUIDE})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Made-up rows: rsIDs, positions and genotypes are not taken from any person.
    const ME23: &[u8] = b"# This data file generated by 23andMe at: Mon Jan 01 00:00:00 2024\n# rsid\tchromosome\tposition\tgenotype\nrs100000001\t1\t10001\tAA\n";
    const ANCESTRY: &[u8] =
        b"#AncestryDNA raw data download\nrsid\tchromosome\tposition\tallele1\tallele2\nrs100000001\t1\t10001\tA\tA\n";
    const MYHERITAGE: &[u8] = b"RSID,CHROMOSOME,POSITION,RESULT\n\"rs100000001\",\"1\",\"10001\",\"AA\"\n";
    const BARE: &[u8] = b"rs100000001\t1\t10001\tAG\nrs100000002\t2\t20002\tCC\ni100000003\tMT\t303\tT\n";

    #[test]
    fn chip_exports_are_named() {
        for head in [ME23, ANCESTRY, MYHERITAGE, BARE] {
            assert!(is_chip_text(head), "{}", String::from_utf8_lossy(head));
        }
        let bom = [b"\xef\xbb\xbf".as_slice(), MYHERITAGE].concat();
        assert!(is_chip_text(&bom));
    }

    #[test]
    fn other_text_is_not_a_chip_file() {
        for head in [
            b"hello".as_slice(),
            b"date,glucose\n2026-01-01,5.4\n",
            b"rs100000001 is a variant I read about\n",
            b"rs1\t1\t5\tAA\n",
            b"##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\n",
        ] {
            assert!(!is_chip_text(head), "{}", String::from_utf8_lossy(head));
        }
    }

    /// #450: a notes file that names a vendor is not an export; a vendor comment with one genotype row is.
    #[test]
    fn a_vendor_name_alone_is_not_a_chip_file() {
        for head in [
            b"# MyHeritage report\n\nI took the test in 2024. Ask about the lactase result.\n".as_slice(),
            b"# Notes on my 23andMe results\n## Ancestry\nMostly Iberian.\n- rs100000001 came up as AG\n",
            b"#AncestryDNA raw data download\n",
            b"# Family Tree DNA\nrs100000001\t1\n",
        ] {
            assert!(!is_chip_text(head), "{}", String::from_utf8_lossy(head));
        }
        for head in [
            b"#AncestryDNA raw data download\nrs100000001\t1\t10001\tA\tA\n".as_slice(),
            b"rs100000001\t1\t10001\tAG\n# This data file generated by 23andMe\n",
        ] {
            assert!(is_chip_text(head), "{}", String::from_utf8_lossy(head));
        }
    }

    #[test]
    fn reads_and_text_vcfs_are_named() {
        for name in [
            "s.bam",
            "s.cram",
            "s_r1.fastq.gz",
            "s.fq.gz",
            "s.fastq",
            "s.bam.bai",
            "s.ora",
        ] {
            assert_eq!(reads_kind(name, b"\x1f\x8b"), Some(READS), "{name}");
        }
        assert_eq!(reads_kind("whatever", b"CRAM\x03\x01"), Some(READS));
        assert_eq!(reads_kind("s.vcf.gz", b"\x1f\x8b"), None);
        assert!(is_vcf_text(b"##fileformat=VCFv4.2\n"));
        assert!(!is_vcf_text(b"\x1f\x8b\x08"));
    }

    #[test]
    fn every_refusal_points_to_owngenome() {
        for kind in [CHIP, READS, VCF_TEXT] {
            let why = refusal(kind).unwrap_or_default();
            assert!(why.contains("OwnGenome") && why.contains("genome_facts.json"), "{why}");
        }
        assert!(refusal("pdf").is_none());
        assert!(lone_vcf_refusal().contains("OwnGenome"));
    }
}
