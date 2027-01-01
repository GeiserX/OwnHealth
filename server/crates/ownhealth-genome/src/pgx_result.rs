//! What one genome file says about a drug gene, and whether two files say different things (#567).

const POOR: &str = "poor metabolizer";
const INTERMEDIATE: &str = "intermediate metabolizer";
const NORMAL: &str = "normal metabolizer";
const ULTRARAPID: &str = "ultrarapid metabolizer";

/// One file's result for a non-HLA drug gene, without the spelling that differs between files.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PgxResult {
    phenotype: Option<String>,
    score: Option<String>,
    /// The phenotype that CPIC gives the score.
    scored_as: Option<&'static str>,
    genotype: Option<Genotype>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Genotype {
    /// `*4` for `*4`, `*4A` and `*4.001`, with a copy number (`*2x2`) and each allele of a tandem (`*36+*10`), in one
    /// order.
    Star(Vec<String>),
    /// Any other notation, such as `Reference/c.1905+1G>A`.
    Other(Vec<String>),
}

fn star(allele: &str) -> Option<String> {
    let parts: Option<Vec<String>> = allele.split('+').map(|a| star_part(a.trim())).collect();
    Some(parts?.join("+"))
}

fn star_part(allele: &str) -> Option<String> {
    let rest = allele.strip_prefix('*')?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let copies: String = rest
        .rsplit_once('x')
        .map(|(_, n)| n.chars().take_while(char::is_ascii_digit).collect())
        .unwrap_or_default();
    (!digits.is_empty()).then(|| {
        if copies.is_empty() {
            format!("*{digits}")
        } else {
            format!("*{digits}x{copies}")
        }
    })
}

/// The one spelling of a phenotype in lower case, for every comparison: files write "metabolizer" or "metaboliser".
pub fn phenotype_word(phenotype: &str) -> String {
    phenotype.replace("metaboliser", "metabolizer")
}

/// `v` in lower case and one spelling, without the gene's name in front.
fn bare(gene: &str, v: Option<&str>) -> Option<String> {
    let v = v?.trim().to_lowercase();
    let v = v
        .strip_prefix(&gene.to_lowercase())
        .unwrap_or(&v)
        .trim_start_matches([':', ' '])
        .trim();
    (!v.is_empty()).then(|| phenotype_word(v))
}

/// A phenotype that says there is no result, in the spelling of `bare`.
const NO_RESULT: [&str; 3] = ["unknown", "no result", "indeterminate"];

/// Whether the phenotype that a guidance entry is written for is the one of the result. A label that names no
/// phenotype, or that says there is no result, fits none.
pub fn label_fits(gene: &str, phenotype: Option<&str>, label: &str) -> bool {
    let label = bare(gene, Some(label)).filter(|l| !NO_RESULT.contains(&l.as_str()));
    label.is_some() && label == bare(gene, phenotype)
}

/// The alleles of a diplotype without the gene's name, in one order, each as the file writes it.
fn alleles(gene: &str, diplotype: Option<&str>) -> Vec<String> {
    let d = bare(gene, diplotype).unwrap_or_default();
    // a file can write the gene's name before each allele
    let mut alleles: Vec<String> = d.split(['/', '|']).filter_map(|a| bare(gene, Some(a))).collect();
    alleles.sort();
    alleles
}

/// The phenotype that CPIC gives an activity score, for the genes it looks up by score.
pub fn scored_as(gene: &str, score: f64) -> Option<&'static str> {
    // the CPIC lookup takes a score only when it parses to the key exactly, so this reading is exact too
    let is = |values: &[f64]| values.contains(&score);
    match gene.to_uppercase().as_str() {
        "CYP2D6" if is(&[0.0]) => Some(POOR),
        "CYP2D6" if score > 0.0 && score < 1.25 => Some(INTERMEDIATE),
        "CYP2D6" if (1.25..=2.25).contains(&score) => Some(NORMAL),
        "CYP2D6" if score > 2.25 => Some(ULTRARAPID),
        "CYP2C9" | "DPYD" if is(&[0.0, 0.5]) => Some(POOR),
        "CYP2C9" | "DPYD" if is(&[1.0, 1.5]) => Some(INTERMEDIATE),
        "CYP2C9" | "DPYD" if is(&[2.0]) => Some(NORMAL),
        _ => None,
    }
}

fn differ<T: PartialEq>(a: Option<&T>, b: Option<&T>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a != b)
}

impl PgxResult {
    pub fn new(gene: &str, phenotype: Option<&str>, score: Option<f64>, diplotype: Option<&str>) -> PgxResult {
        let alleles = alleles(gene, diplotype);
        let genotype =
            (!alleles.is_empty()).then(|| match alleles.iter().map(|a| star(a)).collect::<Option<Vec<_>>>() {
                Some(mut stars) => {
                    stars.sort();
                    Genotype::Star(stars)
                }
                None => Genotype::Other(alleles),
            });
        PgxResult {
            phenotype: bare(gene, phenotype),
            score: score.map(|s| s.to_string()),
            scored_as: score.and_then(|s| scored_as(gene, s)),
            genotype,
        }
    }

    /// Whether the two are different results. A field that only one file gives is no difference in itself. It is
    /// no agreement either: two results that share neither a phenotype nor a score are not known to agree, and
    /// neither hides the other. A score that CPIC reads as another phenotype than the one a file without a score
    /// gives is a difference. Two notations of a genotype are not compared.
    pub fn differs(&self, other: &PgxResult) -> bool {
        if self == other {
            return false;
        }
        let genotype = match (&self.genotype, &other.genotype) {
            (Some(Genotype::Star(a)), Some(Genotype::Star(b)))
            | (Some(Genotype::Other(a)), Some(Genotype::Other(b))) => a != b,
            _ => false,
        };
        // `plain` has a phenotype and no score, and the score of `scored` stands for another one
        let score_says_other = |plain: &PgxResult, scored: &PgxResult| {
            let known = plain
                .phenotype
                .as_deref()
                .filter(|p| [POOR, INTERMEDIATE, NORMAL, ULTRARAPID].contains(p));
            plain.score.is_none() && differ(known.as_ref(), scored.scored_as.as_ref())
        };
        let shared =
            (self.phenotype.is_some() && other.phenotype.is_some()) || (self.score.is_some() && other.score.is_some());
        genotype
            || !shared
            || score_says_other(self, other)
            || score_says_other(other, self)
            || differ(self.phenotype.as_ref(), other.phenotype.as_ref())
            || differ(self.score.as_ref(), other.score.as_ref())
    }
}

/// Whether any two of the results differ. A result that gives less than the others does not join two that differ.
pub fn any_differ(results: &[PgxResult]) -> bool {
    results
        .iter()
        .enumerate()
        .any(|(i, a)| results[i + 1..].iter().any(|b| a.differs(b)))
}

#[cfg(test)]
mod tests {
    use super::{PgxResult, any_differ, label_fits};

    fn r(phenotype: &str, score: Option<f64>, diplotype: &str) -> PgxResult {
        let some = |v| Some(v).filter(|v: &&str| !v.is_empty());
        PgxResult::new("CYP2D6", some(phenotype), score, some(diplotype))
    }

    #[test]
    fn a_label_that_names_no_phenotype_fits_no_result() {
        for label in ["", " ", "CYP2D6", "cyp2d6 ", "Unknown", "Indeterminate", "No result"] {
            for phenotype in [None, Some(""), Some("CYP2D6"), Some("Poor Metabolizer"), Some(label)] {
                assert!(!label_fits("CYP2D6", phenotype, label), "{label:?} {phenotype:?}");
            }
        }
        assert!(label_fits(
            "CYP2D6",
            Some("Poor Metabolizer"),
            "CYP2D6 poor metabolizer"
        ));
        assert!(!label_fits("CYP2D6", None, "Poor Metabolizer"));
    }

    #[test]
    fn a_score_is_read_as_a_phenotype_only_when_it_is_the_score_itself() {
        use super::{INTERMEDIATE, POOR, scored_as};
        assert_eq!(scored_as("CYP2C9", 0.5), Some(POOR));
        assert_eq!(scored_as("CYP2C9", 0.5000000001), None);
        assert_eq!(scored_as("DPYD", 1.0), Some(INTERMEDIATE));
        assert_eq!(scored_as("DPYD", 0.9999999999), None);
        // CYP2D6 reads a band, not one score
        assert_eq!(scored_as("CYP2D6", 0.0), Some(POOR));
        assert_eq!(scored_as("CYP2D6", 0.0000000001), Some(INTERMEDIATE));
    }

    #[test]
    fn spelling_is_no_difference() {
        let a = r("Normal Metabolizer", Some(2.0), "*1/*2");
        for b in [
            r("CYP2D6 normal metabolizer", Some(2.0), "*2|*1"),
            r("Normal Metaboliser", Some(2.0), "*1/*2"),
            r("Normal Metabolizer", Some(2.0), "CYP2D6 *2A/*1.001"),
            r("Normal Metabolizer", Some(2.0), "CYP2D6*1/CYP2D6*2"),
            r("Normal Metabolizer", Some(2.0), "CYP2D6:*1/CYP2D6:*2"),
            r("Normal Metabolizer", Some(2.0), "Reference/Reference"),
            r("Normal Metabolizer", None, "*1/*2"),
            r("Normal Metabolizer", None, ""),
            r("", Some(2.0), ""),
        ] {
            assert!(!a.differs(&b) && !b.differs(&a), "{b:?}");
        }
    }

    #[test]
    fn a_different_phenotype_score_or_genotype_is_a_difference() {
        let a = r("Normal Metabolizer", Some(2.0), "*1/*2");
        for b in [
            r("Poor Metabolizer", None, ""),
            r("Poor Metaboliser", None, ""),
            r("Normal Metabolizer", Some(1.5), "*1/*2"),
            r("Normal Metabolizer", Some(2.0), "*1/*1"),
            r("Normal Metabolizer", None, "*1x2/*2"),
            r("Normal Metabolizer", None, "CYP2D6*1/CYP2D6*9"),
            r("Normal Metabolizer", None, "CYP2D6:*1/CYP2D6:*9"),
            r("Normal Metabolizer", None, "*1/*2+*10"),
        ] {
            assert!(a.differs(&b) && b.differs(&a), "{b:?}");
        }
    }

    #[test]
    fn a_missing_value_hides_no_difference_and_shows_no_agreement() {
        let plain = r("Normal Metabolizer", None, "");
        let (two, less) = (
            r("Normal Metabolizer", Some(2.0), ""),
            r("Normal Metabolizer", Some(1.5), ""),
        );
        assert!(!plain.differs(&two) && !plain.differs(&less));
        assert!(any_differ(&[plain.clone(), two.clone(), less]));
        assert!(!any_differ(&[plain.clone(), two]));
        assert!(plain.differs(&r("", Some(0.0), "")), "nothing in common to compare");
        assert!(
            plain.differs(&r("", None, "*4/*4")),
            "a genotype alone says no phenotype"
        );
        // the score of a file that contradicts its own phenotype is not hidden by a file that gives no score
        let odd = r("Normal Metabolizer", Some(0.0), "");
        assert!(plain.differs(&odd) && odd.differs(&plain));
        let blank = r("", None, "A/G");
        assert!(!blank.differs(&r("", None, "G/A")));
        assert!(blank.differs(&r("", None, "A/A")));
    }
}
