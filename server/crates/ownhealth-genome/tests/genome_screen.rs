//! The Genome screen (v0.3): a PGx call made against an older CPIC or PharmCAT release reads Stale
//! with the OwnGenome steps to re-run, a PRS outside its validated coverage or ancestry has no
//! percentile, a rare P/LP from a chip carries the cited PPV note, and the CPIC gene grid answers
//! every gene with its call or why there is none.

mod common;

use chrono::NaiveDate;
use common::{R, env, fact_mut};
use ownhealth_genome::findings::{CpicChange, PgxReleases, Release, RerunStep, pgx_grid};
use ownhealth_genome::withdrawal::{list_withdrawn, withdraw};
use ownhealth_genome::{FindingsQuery, Gate, list_findings_typed, pgx_for_drug, synthetic};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap_or_default()
}

fn e4() -> FindingsQuery<'static> {
    FindingsQuery {
        min_evidence: Some("E4"),
        ..Default::default()
    }
}

/// The three OwnGenome steps that make a PGx call again, as the shipped file names them.
fn steps() -> Value {
    json!([
        {"step": 36, "name": "pgx-consensus", "cite": "https://github.com/GeiserX/OwnGenome/blob/main/docs/36-pgx-consensus.md"},
        {"step": 7, "name": "pharmacogenomics", "cite": "https://github.com/GeiserX/OwnGenome/blob/main/docs/07-pharmacogenomics.md"},
        {"step": 27, "name": "cpic-lookup", "cite": "https://github.com/GeiserX/OwnGenome/blob/main/docs/27-cpic-lookup.md"},
    ])
}

fn finding<'a>(found: &'a [Value], gene: &str) -> &'a Value {
    found
        .iter()
        .find(|f| f["gene"] == gene)
        .unwrap_or_else(|| panic!("no {gene} finding"))
}

/// The plan's case: a call made against CPIC 2025-01, a TPMT change in 2026-02, nothing for CYP2C19.
#[test]
fn a_cpic_change_after_the_call_marks_only_its_gene_stale() {
    let rel = PgxReleases {
        cpic_changes: vec![
            CpicChange {
                date: "2026-02-03".into(),
                genes: vec!["TPMT".into()],
            },
            CpicChange {
                date: "2024-11-20".into(),
                genes: vec!["CYP2C19".into()],
            },
        ],
        pharmcat: Some(Release {
            version: "3.4.0".into(),
            released: "2026-07-14".into(),
        }),
        rerun_steps: serde_json::from_value::<Vec<RerunStep>>(steps()).unwrap_or_default(),
    };
    let dbv = json!({"cpic": "2025-01", "pharmcat": "3.4.0"});
    let on = day(2026, 11, 7);
    assert_eq!(
        rel.stale("TPMT", &dbv, on),
        Some(json!({"since": "2026-02-03", "by": ["CPIC 2026-02-03"], "rerun_steps": steps()}))
    );
    assert_eq!(rel.stale("CYP2C19", &dbv, on), None);
    // a change inside the month the call was made against is not newer than it
    assert_eq!(
        rel.stale("TPMT", &json!({"cpic": "2026-02", "pharmcat": "3.4.0"}), on),
        None
    );
    // nor one the reader's as_of has not reached yet
    assert_eq!(rel.stale("TPMT", &dbv, day(2026, 1, 31)), None);
    // an older PharmCAT minor makes every gene stale, from the day that release came out
    let old = json!({"cpic": "2026-09", "pharmcat": "3.1.0"});
    assert_eq!(
        rel.stale("CYP2C19", &old, on),
        Some(json!({"since": "2026-07-14", "by": ["PharmCAT 3.4.0"], "rerun_steps": steps()}))
    );
    assert_eq!(rel.stale("CYP2C19", &old, day(2026, 7, 13)), None);
    // a patch release is not a new minor; an unreadable version is never called stale
    assert_eq!(
        rel.stale("CYP2C19", &json!({"cpic": "2026-09", "pharmcat": "v3.4.2"}), on),
        None
    );
    assert_eq!(
        rel.stale("CYP2C19", &json!({"cpic": "latest", "pharmcat": "dev"}), on),
        None
    );
}

/// The shipped files load: the CPIC change log, the latest PharmCAT release and the steps to re-run.
#[test]
fn the_shipped_release_data_loads() {
    let rel = PgxReleases::shipped();
    assert!(rel.cpic_changes.len() > 100, "{}", rel.cpic_changes.len());
    assert!(rel.cpic_changes.iter().any(|c| c.genes.iter().any(|g| g == "TPMT")));
    assert!(rel.pharmcat.as_ref().is_some_and(|p| p.version.starts_with('3')));
    assert_eq!(serde_json::to_value(&rel.rerun_steps).unwrap_or_default(), steps());
}

#[tokio::test]
async fn findings_and_check_drug_say_stale_with_the_steps_to_rerun() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pharmcat = PgxReleases::shipped()
        .pharmcat
        .as_ref()
        .map(|p| p.version.clone())
        .unwrap_or_default();
    // the control: called against the snapshot's own CPIC date and the latest PharmCAT, nothing is stale
    let mut facts = synthetic::alex_facts();
    facts["provenance"]["db_versions"]["cpic"] = json!("2026-11-07");
    facts["provenance"]["db_versions"]["pharmcat"] = json!(pharmcat);
    let current = env().await?;
    let mut cc = current.conn().await?;
    current.seed(&mut cc, "alex", &facts, &[]).await?;
    let found = list_findings_typed(&mut cc, current.profile("alex"), &Gate::new(true, false), &e4()).await?;
    assert!(
        found.findings.iter().all(|f| f["stale"].is_null()),
        "{:?}",
        found.findings
    );
    // the same file called against CPIC 2025-01: TPMT changed in CPIC since
    facts["provenance"]["db_versions"]["cpic"] = json!("2025-01");
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &facts, &[]).await?;
    let found = list_findings_typed(&mut c, alex, &Gate::new(true, false), &e4()).await?;
    let tpmt = &finding(&found.findings, "TPMT")["stale"];
    assert_eq!(tpmt["rerun_steps"], steps(), "{tpmt}");
    assert!(
        tpmt["by"][0].as_str().unwrap_or_default().starts_with("CPIC 20"),
        "{tpmt}"
    );
    // an HLA-B call is CPIC guidance too, and HLA-B changed in CPIC after 2025-01
    let hla = &finding(&found.findings, "HLA-B")["stale"];
    assert!(
        hla["by"][0].as_str().unwrap_or_default().starts_with("CPIC 20"),
        "{hla}"
    );
    // only PGx and HLA calls go stale
    assert_eq!(finding(&found.findings, "CFTR")["stale"], Value::Null);
    let aza = pgx_for_drug(&mut c, alex, "RxNorm:1256", None).await?;
    let row = aza.iter().find(|r| r["gene"] == "TPMT").cloned().unwrap_or_default();
    assert_eq!(row["stale"], *tpmt);
    Ok(())
}

#[tokio::test]
async fn a_prs_outside_its_coverage_or_ancestry_has_no_percentile() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let mut facts = synthetic::alex_facts();
    let prs = |facts: &mut Value| -> Value {
        let at = facts["facts"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .find(|f| f["category"] == "prs");
        at.cloned().unwrap_or_default()
    };
    assert_eq!(prs(&mut facts)["value"]["percentile"], 86);
    e.seed(&mut c, "alex", &facts, &[]).await?;
    let found = list_findings_typed(&mut c, alex, &Gate::new(true, false), &e4()).await?;
    let ok = found
        .findings
        .iter()
        .find(|f| f["category"] == "prs")
        .cloned()
        .unwrap_or_default();
    assert_eq!(ok["prs"], json!({"status": "interpretable", "reason_code": null}));
    assert_eq!(ok["value"]["percentile"], 86);

    for (field, value, code) in [
        ("matched_pct", json!(70.0), "low_variant_match"),
        ("evaluated_in", json!(["EAS"]), "ancestry_outside_evaluation"),
    ] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut facts = synthetic::alex_facts();
        for f in facts["facts"].as_array_mut().into_iter().flatten() {
            if f["category"] == "prs" {
                f["value"][field] = value.clone();
            }
        }
        e.seed(&mut c, "alex", &facts, &[]).await?;
        let found = list_findings_typed(&mut c, e.profile("alex"), &Gate::new(true, false), &e4()).await?;
        let f = found
            .findings
            .iter()
            .find(|f| f["category"] == "prs")
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            f["prs"],
            json!({"status": "not_interpretable", "reason_code": code}),
            "{field}"
        );
        let text = serde_json::to_string(&f)?;
        // the number is gone everywhere, the producer's own sentence that quotes it too
        assert!(!text.contains("86") && !text.contains("percentile"), "{field}: {text}");
        assert_eq!(f["value"]["pgs_id"], "PGS000018");
    }
    Ok(())
}

/// The numbers that place a person in a score, made up. Two of the keys are in no list OwnHealth has.
const POSITION: [(&str, f64); 6] = [
    ("percentile", 86.4),
    ("z_norm1", 1.1127),
    ("z_norm2", 1.0793),
    ("z_score", 1.0951),
    ("percentile_adjusted", 85.9),
    ("place_in_group", 864.5),
];
const TWO_POSITIONS: &str = "SCORE-TEXT: rank 86.4 in the group, adjusted percentile 85.9.";

/// Alex's file with the score of `value`, and the numbers of [`POSITION`] beside it.
fn score_file(value: &Value) -> Value {
    let mut facts = synthetic::alex_facts();
    for f in facts["facts"].as_array_mut().into_iter().flatten() {
        if f["category"] == "prs" {
            f["summary"] = json!(TWO_POSITIONS);
            f["confidence"]["level"] = json!("low");
            for (k, v) in value.as_object().into_iter().flatten() {
                f["value"][k] = v.clone();
            }
            for (k, v) in POSITION {
                f["value"][k] = json!(v);
            }
        }
    }
    facts
}

fn score_of(findings: &[Value]) -> Value {
    let score = findings.iter().find(|f| f["category"] == "prs");
    score.cloned().unwrap_or_default()
}

/// A refused score tells no position: not under a key nobody listed, not as a word, not in the file's sentence. The
/// list of withdrawn findings is a second way out.
#[tokio::test]
async fn a_refused_prs_tells_its_position_nowhere() -> R {
    let known = json!({"condition": "coronary artery disease", "pgs_id": "PGS000018", "reference": "HGDP+1kGP"});
    for (said, code) in [
        (
            json!({"matched_pct": 70.5, "most_similar_pop": "EUR", "evaluated_in": ["EUR"]}),
            "low_variant_match",
        ),
        (
            json!({"matched_pct": 97.2, "most_similar_pop": "EUR", "evaluated_in": ["EAS"]}),
            "ancestry_outside_evaluation",
        ),
    ] {
        let mut kept = known.clone();
        for (k, v) in said.as_object().into_iter().flatten() {
            kept[k] = v.clone();
        }
        // a second match rate stays beside the first one
        kept["effect_matched_pct"] = json!(66.5);
        let mut value = kept.clone();
        value["phenotype"] = json!("High");
        value["diplotype"] = json!("*4/*4");
        value["activity_score"] = json!(0.5);

        let e = env().await?;
        let mut c = e.conn().await?;
        let alex = e.profile("alex");
        let mut file = score_file(&value);
        for f in file["facts"].as_array_mut().into_iter().flatten() {
            if f["category"] == "prs" {
                f["condition"] = json!({"name": "coronary artery disease", "rank": 86.4});
                f["drug_guidance"] = json!([{"drug": "atorvastatin", "source": "CPIC", "level": "A",
                                             "phenotype": "High", "recommendation": "GUIDE-TEXT: rank 86.4."}]);
            }
        }
        e.seed(&mut c, "alex", &file, &[]).await?;
        let gate = Gate::new(true, false);
        let f = score_of(&list_findings_typed(&mut c, alex, &gate, &e4()).await?.findings);
        assert_eq!(f["prs"], json!({"status": "not_interpretable", "reason_code": code}));
        assert_eq!(f["value"], kept, "{code}");
        assert_eq!(f["title"], "prs · PGS000018", "{code}");
        for k in [
            "summary",
            "phenotype",
            "diplotype",
            "activity_score",
            "guidance_cpic_version",
            "guidance_src",
        ] {
            assert_eq!(f[k], Value::Null, "{code} {k}");
        }
        assert_eq!((&f["drugs"], &f["drug_guidance"]), (&json!([]), &json!([])), "{code}");

        let id = f["id"].as_str().unwrap_or_default().to_string();
        withdraw(&mut c, alex, &id, "made up", None).await?;
        let (listed, _) = list_withdrawn(&mut c, alex, false, |_| false).await?;
        let w = score_of(&listed);
        assert_eq!(w["prs"]["reason_code"], code);
        assert_eq!(w["value"], kept, "{code}");
        assert_eq!(
            (&w["phenotype"], &w["diplotype"]),
            (&Value::Null, &Value::Null),
            "{code}"
        );

        for out in [&f, &w] {
            assert_eq!(out["condition"], json!({"name": "coronary artery disease"}), "{code}");
            let text = out.to_string();
            for word in ["SCORE-TEXT", "GUIDE-TEXT", "High", "*4/*4", "atorvastatin"] {
                assert!(!text.contains(word), "{code} {word}: {text}");
            }
            for (key, number) in POSITION {
                assert!(
                    !text.contains(&format!("\"{key}\"")) && !text.contains(&number.to_string()),
                    "{code} {key}: {text}"
                );
            }
        }
    }
    Ok(())
}

/// The importer takes a condition's name of up to 2,000 characters. A refused score keeps one of at most 200, in the
/// finding and in the list of withdrawn findings, and keeps the codes beside a longer one.
#[tokio::test]
async fn a_refused_prs_keeps_no_long_name_of_its_condition() -> R {
    for (chars, stays) in [(200, true), (201, false)] {
        let name = "é".repeat(chars);
        let mut file = score_file(&json!({"matched_pct": 70.5}));
        for f in file["facts"].as_array_mut().into_iter().flatten() {
            if f["category"] == "prs" {
                f["condition"] = json!({"name": name, "mondo": "MONDO:0005010", "inheritance": "complex"});
            }
        }
        let mut kept = json!({"mondo": "MONDO:0005010", "inheritance": "complex"});
        if stays {
            kept["name"] = json!(name);
        }
        let e = env().await?;
        let mut c = e.conn().await?;
        let alex = e.profile("alex");
        e.seed(&mut c, "alex", &file, &[]).await?;
        let found = list_findings_typed(&mut c, alex, &Gate::new(true, false), &e4()).await?;
        let f = score_of(&found.findings);
        let id = f["id"].as_str().unwrap_or_default().to_string();
        withdraw(&mut c, alex, &id, "made up", None).await?;
        let (listed, _) = list_withdrawn(&mut c, alex, false, |_| false).await?;
        for out in [&f, &score_of(&listed)] {
            assert_eq!(out["prs"]["reason_code"], "low_variant_match", "{chars}: {out}");
            assert_eq!(out["condition"], kept, "{chars}");
            assert_eq!(out.to_string().contains(&name), stays, "{chars}: {out}");
        }
    }
    Ok(())
}

/// The file's own words can quote the rank too: its limitations, and why it gives this evidence and this confidence. They
/// stay away with the rest, whatever the reason of the refusal. The levels and the condition's name stay.
#[tokio::test]
async fn a_refused_prs_brings_no_words_of_the_file_on_its_rank() -> R {
    let limits = json!([
        "LIMIT-TEXT: rank 86.4 of the group.",
        "LIMIT-TEXT: adjusted percentile 85.9."
    ]);
    let (basis, native) = ("BASIS-TEXT: rank 86.4.", "NATIVE-TEXT: percentile 85.9.");
    for (matched, pop, evaluated, code) in [
        (70.5, "EUR", "EUR", Some("low_variant_match")),
        (97.2, "EUR", "EAS", Some("ancestry_outside_evaluation")),
        (97.2, "reference", "reference", Some("ancestry_outside_evaluation")),
        (97.2, "EUR", "EUR", None),
    ] {
        let mut file = score_file(&json!({
            "matched_pct": matched, "most_similar_pop": pop, "evaluated_in": [evaluated]
        }));
        for f in file["facts"].as_array_mut().into_iter().flatten() {
            if f["category"] == "prs" {
                f["condition"] = json!({"name": "coronary artery disease"});
                f["limitations"] = limits.clone();
                f["confidence"]["basis"] = json!(basis);
                f["evidence"]["native"] = json!(native);
                // a cited variant brings the same words again, beside its ClinVar record
                f["variants"] = json!([{
                    "chrom": "chr1", "pos": 1_000_000, "ref": "C", "alt": "T", "rsid": "rs999000082",
                    "clinvar_variation_id": 999082,
                    "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
                }]);
            }
        }
        let e = env().await?;
        let mut c = e.conn().await?;
        e.seed(&mut c, "alex", &file, &[]).await?;
        let found = list_findings_typed(&mut c, e.profile("alex"), &Gate::new(true, false), &e4()).await?;
        let f = score_of(&found.findings);
        let at = format!("{matched} {pop} {evaluated}: {f}");
        assert_eq!(f["prs"]["reason_code"], json!(code), "{at}");
        assert_eq!(
            (&f["evidence"], &f["confidence"]),
            (&json!("E3"), &json!("low")),
            "{at}"
        );
        assert_eq!(f["condition"]["name"], "coronary artery disease", "{at}");
        assert_eq!(f["clinvar"]["variation_id"], 999082, "{at}");
        if code.is_some() {
            assert_eq!(f["limitations"], json!([]), "{at}");
            for words in [&f["confidence_basis"], &f["evidence_native"], &f["clinvar"]["native"]] {
                assert_eq!(words, &Value::Null, "{at}");
            }
            for quoted in ["LIMIT-TEXT", "BASIS-TEXT", "NATIVE-TEXT", "86.4", "85.9"] {
                assert!(!f.to_string().contains(quoted), "{quoted} {at}");
            }
        } else {
            let told: Vec<&Value> = f["limitations"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|l| &l["text"])
                .collect();
            assert_eq!(json!(told), limits, "{at}");
            assert_eq!(f["confidence_basis"], basis, "{at}");
            assert_eq!(
                (&f["evidence_native"], &f["clinvar"]["native"]),
                (&json!(native), &json!(native)),
                "{at}"
            );
        }
    }
    Ok(())
}

/// "reference" in place of a group says that the group is not known, so no evaluation covers it, even one that lists
/// the same word. It never goes out as the name of a population. An empty name says no more.
#[tokio::test]
async fn a_prs_of_an_unknown_group_is_refused() -> R {
    for (pop, evaluated) in [
        ("reference", json!(["EUR"])),
        ("reference", json!(["reference"])),
        ("Reference", json!(["EUR", "Reference"])),
        (" Reference ", json!([" Reference "])),
        ("", json!(["EUR", ""])),
        ("  ", json!(["  "])),
    ] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let file = score_file(&json!({"most_similar_pop": pop, "evaluated_in": evaluated}));
        e.seed(&mut c, "alex", &file, &[]).await?;
        let found = list_findings_typed(&mut c, e.profile("alex"), &Gate::new(true, false), &e4()).await?;
        let f = score_of(&found.findings);
        assert_eq!(
            f["prs"]["reason_code"], "ancestry_outside_evaluation",
            "{pop} {evaluated}"
        );
        assert_eq!(f["title"], "prs · PGS000018", "{pop} {evaluated}");
        assert_eq!(f["value"].get("most_similar_pop"), None, "{pop} {evaluated}");
        assert_eq!(f["value"].get("percentile"), None, "{pop} {evaluated}");
    }
    Ok(())
}

/// A score that applies keeps everything its file says, with the confidence beside it.
#[tokio::test]
async fn an_interpretable_prs_keeps_every_value() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let file = score_file(&json!({"effect_matched_pct": 96.5}));
    e.seed(&mut c, "alex", &file, &[]).await?;
    let found = list_findings_typed(&mut c, e.profile("alex"), &Gate::new(true, false), &e4()).await?;
    let f = score_of(&found.findings);
    let stored = score_of(file["facts"].as_array().map_or(&[][..], Vec::as_slice));
    assert_eq!(f["prs"], json!({"status": "interpretable", "reason_code": null}));
    assert_eq!(f["value"], stored["value"]);
    for (key, number) in POSITION {
        assert_eq!(f["value"][key], number, "{key}");
    }
    assert_eq!(f["summary"]["text"], TWO_POSITIONS);
    assert!(f["title"].as_str().is_some_and(|t| t.contains("86.4")), "{f}");
    assert_eq!(f["confidence"], "low");
    Ok(())
}

#[tokio::test]
async fn a_rare_plp_from_a_chip_carries_the_cited_ppv_note() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let sam = e.profile("sam");
    e.seed(&mut c, "sam", &synthetic::chip_with_rare_brca2(), &[]).await?;
    let found = list_findings_typed(&mut c, sam, &Gate::new(true, false), &e4()).await?;
    let brca2 = finding(&found.findings, "BRCA2");
    assert_eq!(brca2["confidence"], "unconfirmed");
    assert_eq!(
        brca2["chip_note"],
        json!({"code": "chip_rare_unconfirmed", "ppv_pct": 16, "cite": "https://pubmed.ncbi.nlm.nih.gov/33589468/"})
    );
    // a common PGx call from the same chip is not a rare P/LP: no note
    assert_eq!(finding(&found.findings, "CYP2C19")["chip_note"], Value::Null);
    let chip = found
        .limitations
        .iter()
        .find(|l| l.starts_with("Chip"))
        .cloned()
        .unwrap_or_default();
    assert!(chip.contains("16%") && chip.contains("PMID 33589468"), "{chip}");
    Ok(())
}

#[tokio::test]
async fn the_grid_answers_every_cpic_gene_with_its_call_or_why_not() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut facts = synthetic::alex_facts();
    // FMR1 is not a CPIC gene; drop NUDT15 from the coverage map and mark UGT1A1 not assessed
    let cov: Vec<Value> = facts["coverage"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["id"] != "NUDT15")
        .map(|c| {
            let mut c = c.clone();
            if c["id"] == "UGT1A1" {
                c = json!({"scope": "gene", "id": "UGT1A1", "panel": "cpic", "state": "not_assessed", "reason": "not_run"});
            }
            c
        })
        .chain([
            json!({"scope": "gene", "id": "CYP4F2", "panel": "cpic", "state": "partial", "reason": "paralog"}),
            json!({"scope": "gene", "id": "CYP2D6-SV", "panel": "cpic", "state": "not_assessed", "reason": "no_bam"}),
        ])
        .collect();
    facts["coverage"] = json!(cov);
    fact_mut(&mut facts, "TPMT")["value"]["diplotype"] = json!("*1/*1");
    // DPYD with no phenotype and no score of its own and a reference call: its guidance's phenotype decides
    let dpyd = fact_mut(&mut facts, "DPYD");
    dpyd["value"]["phenotype"] = Value::Null;
    dpyd["value"]["activity_score"] = Value::Null;
    for g in dpyd["drug_guidance"].as_array_mut().into_iter().flatten() {
        g["phenotype"] = json!("Intermediate Metabolizer");
    }
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &facts, &[]).await?;
    let found = list_findings_typed(&mut c, alex, &Gate::new(false, false), &e4()).await?;
    let mut meds = BTreeMap::new();
    meds.insert(
        "CYP2C19".to_string(),
        vec![json!({"name": "Omeprazole 20 mg", "src": "src_med"})],
    );
    let grid = pgx_grid(&found, Some(&meds));
    let row = |g: &str| grid.iter().find(|r| r["gene"] == g).cloned().unwrap_or_default();
    let genes: Vec<&str> = grid.iter().filter_map(|r| r["gene"].as_str()).collect();
    for g in [
        "CYP2C19", "CYP2D6", "TPMT", "NUDT15", "UGT1A1", "HLA-A", "HLA-B", "VKORC1",
    ] {
        assert!(genes.contains(&g), "{g} missing from {genes:?}");
    }
    let cyp = row("CYP2C19");
    assert_eq!(
        (
            &cyp["status"],
            &cyp["diplotype"],
            &cyp["phenotype"],
            &cyp["call_state"],
            &cyp["actionable"]
        ),
        (
            &json!("found"),
            &json!("*1/*2"),
            &json!("Intermediate Metabolizer"),
            &json!("alt"),
            &json!(true)
        )
    );
    assert_eq!(cyp["meds"], json!([{"name": "Omeprazole 20 mg", "src": "src_med"}]));
    assert!(cyp["src"].as_str().is_some_and(|s| s.starts_with("src_")), "{cyp}");
    assert_eq!(row("TPMT")["actionable"], false);
    assert_eq!(
        (&row("DPYD")["phenotype"], &row("DPYD")["actionable"]),
        (&Value::Null, &json!(true))
    );
    assert_eq!(row("TPMT")["meds"], json!([]));
    assert_eq!(
        row("HLA-B")["markers"],
        json!([{"marker": "HLA-B*58:01", "present": false}])
    );
    // covered but with no call, not assessed with its reason, absent from the coverage map: all unknown
    assert_eq!(
        (&row("CYP3A5")["status"], &row("CYP3A5")["coverage"]["state"]),
        (&json!("not_assessed"), &json!("assessed"))
    );
    assert_eq!(
        (&row("UGT1A1")["status"], &row("UGT1A1")["coverage"]["reason"]),
        (&json!("not_assessed"), &json!("not_run"))
    );
    assert_eq!(
        (&row("NUDT15")["status"], &row("NUDT15")["coverage"]["reason"]),
        (&json!("not_assessed"), &json!("not_in_coverage_map"))
    );
    // no call on partial coverage is unknown too
    assert_eq!(
        (&row("CYP4F2")["status"], &row("CYP4F2")["coverage"]),
        (
            &json!("not_assessed"),
            &json!({"state": "partial", "reason": "paralog"})
        )
    );
    // CYP2D6-SV is a coverage target of CYP2D6 (its structural variants), not a gene of its own
    assert!(!genes.contains(&"CYP2D6-SV"), "{genes:?}");
    assert_eq!(
        row("CYP2D6")["sv_coverage"],
        json!({"state": "not_assessed", "reason": "no_bam"})
    );
    assert_eq!(row("CYP2C19")["sv_coverage"], Value::Null);
    // without read:records the meds are withheld, not empty
    assert_eq!(pgx_grid(&found, None)[0]["meds"], Value::Null);
    Ok(())
}

/// "withheld" in a gene box means a hidden PGx or HLA call. A hidden carrier result of a minor in a
/// gene that also has a box must not name that gene.
#[tokio::test]
async fn the_grid_names_a_withheld_gene_only_for_a_hidden_pgx_call() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut facts = synthetic::alex_facts();
    for cov in facts["coverage"].as_array_mut().into_iter().flatten() {
        if cov["id"] == "CFTR" {
            cov["panel"] = json!("cpic");
        }
    }
    e.seed(&mut c, "alex", &facts, &[]).await?;
    let found = list_findings_typed(&mut c, e.profile("alex"), &Gate::new(false, true), &e4()).await?;
    let on_file: i64 = sqlx::query_scalar("select count(*) from genome_finding where gene = 'CFTR' and carrier")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(on_file, 1, "the CFTR carrier result that is withheld for a minor");
    assert!(found.findings.iter().all(|f| f["gene"] != "CFTR"));
    let grid = pgx_grid(&found, None);
    let cftr = grid.iter().find(|r| r["gene"] == "CFTR").cloned().unwrap_or_default();
    assert_eq!(cftr["status"], "not_assessed", "{cftr}");

    // the control: a hidden PGx call still reads withheld, never "no call"
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut facts = synthetic::alex_facts();
    // a sensitive fact must sit in the sensitive gene spans when it has variants: this one has none
    let tpmt = fact_mut(&mut facts, "TPMT");
    tpmt["sensitivity"] = json!({"level": "sensitive", "reason": "test"});
    tpmt["variants"] = json!([]);
    e.seed(&mut c, "alex", &facts, &[]).await?;
    let found = list_findings_typed(&mut c, e.profile("alex"), &Gate::new(false, false), &e4()).await?;
    assert!(found.withheld_sensitive > 0);
    let grid = pgx_grid(&found, None);
    let tpmt = grid.iter().find(|r| r["gene"] == "TPMT").cloned().unwrap_or_default();
    assert_eq!((&tpmt["status"], &tpmt["coverage"]), (&json!("withheld"), &Value::Null));
    Ok(())
}
