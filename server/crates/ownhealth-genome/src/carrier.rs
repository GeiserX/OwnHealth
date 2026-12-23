//! When a finding tells a person's carrier state (genomics.md 7): the part of
//! [`crate::ingest::sensitivity_flags`] that a minor's guardians are not shown, whatever category the file
//! gives the finding.
//!
//! One copy of a variant in a gene of the carrier panel says that the child is a carrier. The finding's own
//! category cannot settle that, because a wrong category is the case this rule is for. So a finding that
//! rests on a carrier-panel gene is withheld, except:
//!
//! - a drug-response call in a gene CPIC guides drugs by, which matters for the child's prescriptions now;
//! - a result that is about the child's own health: two copies, one copy on a male's only X, a condition the
//!   file records as dominant, or two different pathogenic variants in the gene.
//!
//! What is missing or unclear in the file never opens an exception. The sensitive and adult-onset rules stand
//! beside this one, and no exception here lifts them.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::clinvar::PLP_CATEGORIES;
use crate::findings::is_guided_drug_gene;
use crate::ingest::{arr, label_flags, places, s, sensitive_fact};
use crate::schema::stored_id;
use crate::sensitive::{carrier_spans_overlapping, is_carrier_gene};

/// The pseudoautosomal regions of the GRCh38 X, where a male has two copies as well
/// (https://www.ncbi.nlm.nih.gov/grc/human).
const X_PAR: [(i64, i64); 2] = [(10_001, 2_781_479), (155_701_383, 156_030_895)];

/// What the rest of one facts file says about a finding of it.
pub struct FileFacts<'a> {
    /// The file declares a male, and neither its karyotype nor its sex check says otherwise.
    male: bool,
    /// The file's findings, without those the person withdrew.
    facts: Vec<&'a Value>,
}

impl<'a> FileFacts<'a> {
    /// `subject` and `qc` are the file's own; `facts` its findings, without those the person withdrew.
    pub fn new(subject: &Value, qc: &Value, facts: Vec<&'a Value>) -> Self {
        let male = s(subject, "declared_sex") == Some("male")
            && s(subject, "inferred_karyotype").is_none_or(|k| k == "XY")
            && s(qc, "sex_check") != Some("mismatch");
        Self { male, facts }
    }
}

/// The copies of a variant a genotype states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Copies {
    Two,
    /// The one copy of a chromosome the person has once.
    Only,
    OneOfTwo,
    Unclear,
}

/// Whether `v` is called and not reference. An imputed genotype is a guess, not a call.
fn is_called(v: &Value) -> bool {
    v.pointer("/genotype/call_state").and_then(Value::as_str) == Some("alt")
        && v.pointer("/genotype/imputed").and_then(Value::as_bool) != Some(true)
}

/// The copies `zygosity` and `gt` agree on. Many callers write the only copy as `1/1`, so `hemi` goes with it.
fn copies(v: &Value) -> Copies {
    let of = |k: &str| v.get("genotype").and_then(|g| s(g, k)).map(str::trim);
    let zygosity = of("zygosity").map(|z| match z {
        "hom" => Copies::Two,
        "hemi" => Copies::Only,
        "het" => Copies::OneOfTwo,
        _ => Copies::Unclear,
    });
    let gt = of("gt").map(|gt| {
        let alleles: Vec<Option<u32>> = gt.split(['/', '|']).map(|a| a.parse().ok()).collect();
        match alleles[..] {
            [Some(a)] if a > 0 => Copies::Only,
            [Some(a), Some(b)] if a == b && a > 0 => Copies::Two,
            [Some(0), Some(a)] | [Some(a), Some(0)] if a > 0 => Copies::OneOfTwo,
            _ => Copies::Unclear,
        }
    });
    match (zygosity, gt) {
        (Some(z), Some(g)) if z == g => z,
        (Some(Copies::Only), Some(Copies::Two)) => Copies::Only,
        (Some(c), None) | (None, Some(c)) => c,
        _ => Copies::Unclear,
    }
}

/// The carrier-panel genes the variant lies in; None when it cannot be placed.
fn panel_genes(v: &Value) -> Option<BTreeSet<&'static str>> {
    Some(
        places(v)?
            .iter()
            .flat_map(|(chrom, start, end)| carrier_spans_overlapping(chrom, *start, *end))
            .map(|span| span.gene.as_str())
            .collect(),
    )
}

/// Whether the variant lies on the part of the X a male has once.
fn on_single_x(v: &Value) -> bool {
    places(v).is_some_and(|all| {
        all.iter()
            .all(|(chrom, start, end)| chrom == "chrX" && X_PAR.iter().all(|(a, b)| end < a || start > b))
    })
}

/// Whether two variants are different ones at different sites: no shared base and no shared identifier.
fn at_different_sites(v: &Value, w: &Value) -> bool {
    let same_id = ["vrs_id", "rsid", "clinvar_variation_id"]
        .iter()
        .any(|k| v.get(k).is_some_and(|x| !x.is_null() && Some(x) == w.get(k)));
    let (Some(a), Some(b)) = (places(v), places(w)) else {
        return false;
    };
    let overlap = |(c, start, end): &(String, i64, i64)| b.iter().any(|(d, x, y)| c == d && start <= y && end >= x);
    !same_id && !a.iter().any(overlap)
}

fn gene_of(fact: &Value) -> String {
    s(fact, "gene").unwrap_or_default().trim().to_uppercase()
}

/// Whether the file reports `fact` and another finding as two different variants in one carrier-panel gene, `v`
/// being the one `fact` cites. Pathogenic is read from the category, because the facts format has no field of
/// its own for it. A finding withheld as sensitive never counts, or the note on `fact` would speak of it.
fn has_second_variant(fact: &Value, v: &Value, file: &FileFacts<'_>) -> bool {
    let is_plp = |f: &Value| s(f, "category").is_some_and(|c| PLP_CATEGORIES.contains(&c));
    let gene = gene_of(fact);
    // one variant that reaches a second carrier-panel gene still tells one copy there
    let in_gene =
        |v: &Value| panel_genes(v).is_some_and(|all| !all.is_empty() && all.iter().all(|g| g.to_uppercase() == gene));
    if !is_plp(fact) || !in_gene(v) {
        return false;
    }
    let id = stored_id(fact);
    file.facts.iter().any(|other| {
        is_plp(other)
            && gene_of(other) == gene
            && stored_id(other) != id
            && !sensitive_fact(other)
            && arr(other, "variants").iter().any(|w| {
                is_called(w) && in_gene(w) && arr(fact, "variants").iter().all(|cited| at_different_sites(cited, w))
            })
    })
}

/// Whether the result at `v` is about the person's own health by itself: both copies, or a male's only one.
fn is_affected(v: &Value, file: &FileFacts<'_>) -> bool {
    match copies(v) {
        Copies::Two => true,
        Copies::Only => file.male && on_single_x(v),
        Copies::OneOfTwo | Copies::Unclear => false,
    }
}

fn is_dominant(fact: &Value) -> bool {
    fact.pointer("/condition/inheritance").and_then(Value::as_str) == Some("AD")
}

/// Whether the finding tells a carrier state, so that a minor's guardians are not shown it. `file` is the
/// facts file it came in.
pub(crate) fn tells_carrier_state(fact: &Value, file: &FileFacts<'_>) -> bool {
    let (.., labelled) = label_flags(fact);
    if labelled {
        return true;
    }
    let category = s(fact, "category").unwrap_or_default();
    let variants = arr(fact, "variants");
    let mut on_panel = Vec::new();
    for v in variants {
        match panel_genes(v) {
            None => return true,
            Some(genes) if !genes.is_empty() => on_panel.push((v, genes)),
            Some(_) => {}
        }
    }
    // A trait may be named after a gene next to its site: the common lactase site, named LCT, lies in MCM6.
    let named = is_carrier_gene(s(fact, "gene")) && !(category == "trait" && !variants.is_empty());
    if on_panel.is_empty() && !named {
        return false;
    }
    if category == "pgx"
        && is_guided_drug_gene(&gene_of(fact))
        && on_panel
            .iter()
            .flat_map(|(_, genes)| genes)
            .all(|g| is_guided_drug_gene(g))
    {
        return false;
    }
    let shown = !on_panel.is_empty()
        && on_panel.iter().all(|(v, _)| {
            is_called(v) && (is_dominant(fact) || is_affected(v, file) || has_second_variant(fact, v, file))
        });
    !shown
}

/// Whether a finding that is shown rests on two variants of one gene, each in one copy, so that its reader has to
/// be told that nobody knows whether both sit on the same copy of the gene.
pub(crate) fn has_unknown_phase(fact: &Value, file: &FileFacts<'_>) -> bool {
    !tells_carrier_state(fact, file)
        && arr(fact, "variants")
            .iter()
            .any(|v| is_called(v) && !is_affected(v, file) && has_second_variant(fact, v, file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::sensitivity_flags;
    use serde_json::json;

    fn site(chrom: &str, pos: i64, zygosity: &str, gt: &str) -> Value {
        json!({"chrom": chrom, "pos": pos, "ref": "G", "alt": "A", "vrs_id": format!("ga4gh:VA.{chrom}-{pos}"),
               "genotype": {"call_state": "alt", "zygosity": zygosity, "gt": gt}})
    }

    fn finding(category: &str, gene: &str, inheritance: &str, variants: &[Value]) -> Value {
        json!({"category": category, "gene": gene, "variants": variants, "condition": {"inheritance": inheritance},
               "id": format!("{category} {gene} {}", variants.first().map_or(0, |v| v["pos"].as_i64().unwrap_or(0))),
               "sensitivity": {"level": "normal"}})
    }

    /// The carrier flag of `fact` in a file of this declared sex that also holds `others`.
    fn hidden_in(sex: &str, fact: &Value, others: &[Value]) -> bool {
        let facts = std::iter::once(fact).chain(others).collect();
        let file = FileFacts::new(&json!({"declared_sex": sex}), &json!({}), facts);
        sensitivity_flags(fact, &file).2
    }

    fn hidden(fact: &Value) -> bool {
        hidden_in("female", fact, &[])
    }

    const HFE: (&str, i64) = ("chr6", 26_092_913);
    const CFTR: (&str, i64) = ("chr7", 117_559_590);
    const DMD: (&str, i64) = ("chrX", 32_000_000);

    fn hfe(zygosity: &str, gt: &str) -> Value {
        site(HFE.0, HFE.1, zygosity, gt)
    }

    fn one_copy() -> Value {
        finding("monogenic_pathogenic", "HFE", "AR", &[hfe("het", "0/1")])
    }

    #[test]
    fn one_copy_is_a_carrier_state_under_every_category() {
        for category in [
            "monogenic_pathogenic",
            "acmg_sf",
            "carrier",
            "trait",
            "risk_marker",
            "hla",
            "pgx",
        ] {
            assert!(
                hidden(&finding(category, "HFE", "AR", &[hfe("het", "0/1")])),
                "{category}"
            );
            // the same category off the panel says nothing of the kind, but for the file's own `carrier`
            let off = finding(category, "MCM6", "AR", &[site("chr2", 135_851_076, "het", "0/1")]);
            assert_eq!(hidden(&off), category == "carrier", "{category}");
        }
        // by its gene when it cites no site, and by its site when its gene is off the panel
        assert!(hidden(&finding("risk_marker", "HFE", "AR", &[])));
        assert!(hidden(&finding("risk_marker", "MCM6", "AR", &[hfe("het", "0/1")])));
        // by the mate of a breakend
        let mut joined = site("chr2", 1_000_000, "het", "0/1");
        joined["alt"] = json!(format!("G]{}:{}]", HFE.0, HFE.1));
        assert!(hidden(&finding("monogenic_pathogenic", "MCM6", "AR", &[joined])));
    }

    #[test]
    fn a_second_variant_does_not_open_one_that_reaches_another_carrier_gene() {
        let other = finding("carrier", "HFE", "AR", &[site(HFE.0, 26_091_128, "het", "0/1")]);
        let open = one_copy();
        assert!(!hidden_in("female", &open, std::slice::from_ref(&other)));
        // the same site joined to one in CFTR: nothing says that CFTR is affected
        let mut joined = open;
        joined["variants"][0]["alt"] = json!(format!("G]{}:{}]", CFTR.0, CFTR.1));
        assert!(hidden_in("female", &joined, &[other]));
    }

    #[test]
    fn two_copies_show_and_an_unclear_genotype_does_not() {
        let shows = |v: Value| !hidden(&finding("monogenic_pathogenic", "HFE", "AR", &[v]));
        assert!(shows(hfe("hom", "1/1")) && shows(hfe("hom", "1|1")));
        let without = |k: &str, zygosity: &str, gt: &str| {
            let mut v = hfe(zygosity, gt);
            if let Some(g) = v["genotype"].as_object_mut() {
                g.shift_remove(k);
            }
            v
        };
        // either field settles it alone
        assert!(shows(without("gt", "hom", "")) && shows(without("zygosity", "", "2/2")));
        for (zygosity, gt) in [
            ("het", "0/1"),
            ("hom", "0/1"),
            ("het", "1/1"),
            ("unknown", "1/1"),
            ("hom", "./."),
        ] {
            assert!(!shows(hfe(zygosity, gt)), "{zygosity} {gt}");
        }
        assert!(!shows(without("gt", "het", "")) && !shows(without("zygosity", "", "1/2")));
        let mut none = hfe("hom", "1/1");
        none["genotype"] = json!({"call_state": "alt"});
        assert!(!shows(none.clone()));
        none["genotype"] = Value::Null;
        assert!(!shows(none));
        for (k, x) in [
            ("call_state", json!("no_call")),
            ("call_state", json!("ref")),
            ("imputed", json!(true)),
        ] {
            let mut v = hfe("hom", "1/1");
            v["genotype"][k] = x;
            assert!(!shows(v), "{k}");
        }
        // every carrier-panel site has to qualify by itself
        let cftr = |zygosity, gt| site(CFTR.0, CFTR.1, zygosity, gt);
        assert!(hidden(&finding(
            "monogenic_pathogenic",
            "HFE",
            "AR",
            &[hfe("hom", "1/1"), cftr("het", "0/1")]
        )));
        assert!(!hidden(&finding(
            "monogenic_pathogenic",
            "HFE",
            "AR",
            &[hfe("hom", "1/1"), cftr("hom", "1/1")]
        )));
    }

    #[test]
    fn the_only_x_copy_of_a_male_shows() {
        let x = |pos, zygosity: &str, gt: &str| {
            finding("monogenic_pathogenic", "DMD", "XL", &[site(DMD.0, pos, zygosity, gt)])
        };
        let hemi = x(DMD.1, "hemi", "1");
        assert!(!hidden_in("male", &hemi, &[]));
        assert!(!hidden_in("male", &x(DMD.1, "hemi", "1/1"), &[]));
        assert!(hidden_in("female", &hemi, &[]) && hidden_in("unknown", &hemi, &[]));
        assert!(hidden_in("male", &x(DMD.1, "het", "0/1"), &[]));
        // one copy on another chromosome, and in the region both sex chromosomes share (SHOX)
        assert!(hidden_in(
            "male",
            &finding("acmg_sf", "HFE", "AR", &[hfe("hemi", "1")]),
            &[]
        ));
        let shox = finding(
            "monogenic_pathogenic",
            "SHOX",
            "AR",
            &[site("chrX", 640_000, "hemi", "1")],
        );
        assert!(hidden_in("male", &shox, &[]));
        let by_file =
            |subject: Value, qc: Value| sensitivity_flags(&hemi, &FileFacts::new(&subject, &qc, vec![&hemi])).2;
        assert!(!by_file(
            json!({"declared_sex": "male", "inferred_karyotype": "XY"}),
            json!({"sex_check": "pass"})
        ));
        assert!(by_file(
            json!({"declared_sex": "male", "inferred_karyotype": "XXY"}),
            json!({})
        ));
        assert!(by_file(
            json!({"declared_sex": "male", "inferred_karyotype": "unknown"}),
            json!({})
        ));
        assert!(by_file(
            json!({"declared_sex": "male"}),
            json!({"sex_check": "mismatch"})
        ));
        assert!(by_file(json!({}), json!({})));
    }

    #[test]
    fn a_condition_recorded_as_dominant_shows() {
        let het = |inheritance| finding("monogenic_pathogenic", "HFE", inheritance, &[hfe("het", "0/1")]);
        assert!(!hidden(&het("AD")));
        for other in ["AR", "XL", "MT", "complex", ""] {
            assert!(hidden(&het(other)), "{other}");
        }
        let mut unread = het("AD");
        unread["variants"][0]["genotype"]["call_state"] = json!("no_call");
        assert!(hidden(&unread));
    }

    #[test]
    fn two_variants_of_two_findings_show_with_a_note_and_no_nearer_case_does() {
        let first = one_copy();
        let second = |category, gene, pos| finding(category, gene, "AR", &[site("chr6", pos, "het", "0/1")]);
        let other_pos = HFE.1 - 1_785;
        let note = |others: &[Value]| {
            let facts = std::iter::once(&first).chain(others).collect();
            has_unknown_phase(&first, &FileFacts::new(&json!({}), &json!({}), facts))
        };
        for category in PLP_CATEGORIES {
            let other = [second(category, "HFE", other_pos)];
            assert!(!hidden_in("female", &first, &other) && note(&other), "{category}");
            // the second one is judged by itself: a finding the file calls `carrier` stays withheld
            let both = std::slice::from_ref(&first);
            assert_eq!(hidden_in("female", &other[0], both), category == "carrier");
        }
        let changed = |k: &str, x: Value| {
            let mut other = second("monogenic_pathogenic", "HFE", other_pos);
            other["variants"][0][k] = x;
            other
        };
        let mut sensitive = second("monogenic_pathogenic", "HFE", other_pos);
        sensitive["sensitivity"]["level"] = json!("sensitive");
        for (why, other) in [
            (
                "not pathogenic by its category",
                second("risk_marker", "HFE", other_pos),
            ),
            ("another gene", second("monogenic_pathogenic", "HLA-B", other_pos)),
            (
                "a site outside the gene",
                second("monogenic_pathogenic", "HFE", 31_355_000),
            ),
            (
                "the same variant under another category",
                second("carrier", "HFE", HFE.1),
            ),
            (
                "the same variant, written elsewhere",
                changed("vrs_id", first["variants"][0]["vrs_id"].clone()),
            ),
            ("not called", changed("genotype", json!({"call_state": "no_call"}))),
            (
                "the reference allele",
                changed("genotype", json!({"call_state": "ref"})),
            ),
            ("withheld as sensitive", sensitive),
        ] {
            let other = [other];
            assert!(hidden_in("female", &first, &other) && !note(&other), "{why}");
        }
        // one finding that cites both sites is one finding
        let both = [hfe("het", "0/1"), site("chr6", other_pos, "het", "0/1")];
        assert!(hidden(&finding("monogenic_pathogenic", "HFE", "AR", &both)));
        // no note on a result that needs no second variant
        let two_copies = finding("monogenic_pathogenic", "HFE", "AR", &[hfe("hom", "1/1")]);
        let other = second("monogenic_pathogenic", "HFE", other_pos);
        let file = FileFacts::new(&json!({}), &json!({}), vec![&two_copies, &other]);
        assert!(!has_unknown_phase(&two_copies, &file));
    }

    #[test]
    fn a_drug_response_call_shows_only_in_a_gene_that_guides_a_drug() {
        let call = |gene, sites: &[Value]| finding("pgx", gene, "", sites);
        let at = |chrom, pos| site(chrom, pos, "het", "0/1");
        let g6pd = at("chrX", 154_536_002);
        for (gene, v) in [
            ("DPYD", at("chr1", 97_450_058)),
            ("VKORC1", at("chr16", 31_096_368)),
            ("UGT1A1", at("chr2", 233_760_498)),
            ("G6PD", g6pd.clone()),
            ("RYR1", at("chr19", 38_448_712)),
            ("SLCO1B1", at("chr12", 21_178_615)),
            ("CYP2C19", at("chr10", 94_781_859)),
        ] {
            assert!(
                !hidden(&call(gene, &[])) && !hidden(&call(gene, std::slice::from_ref(&v))),
                "{gene}"
            );
            // the same site under a disease category follows the disease rule
            let disease = finding("monogenic_pathogenic", gene, "AR", &[v]);
            assert_eq!(hidden(&disease), gene != "CYP2C19", "{gene}");
        }
        assert!(hidden(&call("CFTR", &[])) && hidden(&call("CFTR", &[at(CFTR.0, CFTR.1)])));
        // the call may not carry a site of another carrier-panel gene, nor name a gene that guides no drug
        assert!(hidden(&call("DPYD", &[at("chr1", 97_450_058), at(CFTR.0, CFTR.1)])));
        assert!(hidden(&call("DPYD", &[at(HFE.0, HFE.1)])));
        assert!(hidden(&call("HFE", &[at("chr1", 97_450_058)])));
        // where G6PD and IKBKG overlap, IKBKG guides none
        assert!(hidden(&call("G6PD", &[g6pd, at("chrX", 154_546_061)])));
    }

    #[test]
    fn traits_and_hla_calls_show_only_off_the_panel() {
        let trait_at = |gene, chrom, pos| finding("trait", gene, "", &[site(chrom, pos, "het", "0/1")]);
        assert!(hidden(&trait_at("HERC2", "chr15", 28_120_472)));
        assert!(hidden(&trait_at("MTHFR", "chr1", 11_796_321)));
        assert!(!hidden(&trait_at("LCT", "chr2", 135_851_076)));
        assert!(!hidden(&finding("hla", "HLA-B", "", &[])));
    }

    #[test]
    fn no_exception_lifts_the_sensitive_or_adult_onset_rule() {
        let alone = |f: &Value| sensitivity_flags(f, &FileFacts::new(&json!({}), &json!({}), vec![f]));
        let mut f = finding("monogenic_pathogenic", "HFE", "AD", &[hfe("hom", "1/1")]);
        assert_eq!(alone(&f), (false, false, false));
        f["sensitivity"]["level"] = json!("adult_onset");
        assert_eq!(alone(&f), (true, true, false));
        f["sensitivity"]["level"] = json!("normal");
        f["variants"] = json!([hfe("hom", "1/1"), site("chr19", 44_908_684, "hom", "1/1")]);
        assert_eq!(alone(&f), (true, false, false));
    }
}
