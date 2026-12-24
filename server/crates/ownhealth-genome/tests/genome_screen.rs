//! The Genome screen (v0.3): a PGx call made against an older CPIC or PharmCAT release reads Stale
//! with the OwnGenome steps to re-run, a PRS outside its validated coverage or ancestry has no
//! percentile, a rare P/LP from a chip carries the cited PPV note, and the CPIC gene grid answers
//! every gene with its call or why there is none.

mod common;

use chrono::NaiveDate;
use common::{R, env, fact_mut};
use ownhealth_genome::findings::{CpicChange, PgxReleases, Release, RerunStep, pgx_grid};
use ownhealth_genome::{FindingsQuery, Gate, fact_id, list_findings_typed, pgx_for_drug, synthetic};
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
    // DPYD with no phenotype of its own and a reference call: its guidance's phenotype decides
    let dpyd = fact_mut(&mut facts, "DPYD");
    dpyd["value"]["phenotype"] = Value::Null;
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

/// An HLA result about a disease (coeliac DQ2.5, B*27) imports and is listed, but it changes no CPIC guidance:
/// it gets no pharmacogene box, frames none, and no PharmCAT release makes it stale. A drug marker still does all
/// three.
#[tokio::test]
async fn an_hla_result_about_a_disease_is_no_pharmacogene_call() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let hla = |gene: &str, marker: &str, alleles: Value| {
        json!({
            "id": fact_id("hla", gene, marker), "category": "hla", "gene": gene,
            "value": {"alleles": alleles, "marker": marker, "present": true, "call_state": "alt"},
            "summary": format!("{marker} detected (synthetic)."),
            "evidence": {"level": "E2", "native": "synthetic"},
            "confidence": {"level": "medium", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        })
    };
    let mut facts = synthetic::alex_facts();
    facts["provenance"]["db_versions"]["pharmcat"] = json!("3.1.0");
    let disease = ["HLA-DQ2.5", "HLA-C*06:02", "HLA-DRB1*15:01", "HLA-B*27:05"];
    if let Some(f) = facts["facts"].as_array_mut() {
        f.push(hla("HLA-DQB1", disease[0], json!(["HLA-DQA1*05:01", "HLA-DQB1*02:01"])));
        f.push(hla("HLA-C", disease[1], json!(["HLA-C*06:02", "HLA-C*07:01"])));
        f.push(hla("HLA-DRB1", disease[2], json!(["HLA-DRB1*15:01", "HLA-DRB1*03:01"])));
        f.push(hla("HLA-B", disease[3], json!(["HLA-B*27:05", "HLA-B*44:02"])));
    }
    e.seed(&mut c, "alex", &facts, &[]).await?;
    let mut found = list_findings_typed(&mut c, e.profile("alex"), &Gate::new(false, false), &e4()).await?;
    let listed = |marker: &str| {
        found
            .findings
            .iter()
            .find(|f| f["value"]["marker"] == marker)
            .cloned()
            .unwrap_or_default()
    };
    for marker in disease {
        let f = listed(marker);
        assert_eq!(f["value"]["present"], true, "{marker} is listed: {f}");
        assert_eq!(f["stale"], Value::Null, "{marker}: {f}");
    }
    assert!(listed("HLA-B*58:01")["stale"].is_object(), "a drug marker still ages");

    let grid = pgx_grid(&found, None);
    let genes: Vec<&str> = grid.iter().filter_map(|r| r["gene"].as_str()).collect();
    for gene in ["HLA-DQB1", "HLA-C", "HLA-DRB1"] {
        assert!(!genes.contains(&gene), "{gene} is no pharmacogene: {genes:?}");
    }
    let hla_b = |grid: &[Value]| grid.iter().find(|r| r["gene"] == "HLA-B").cloned().unwrap_or_default();
    let row = hla_b(&grid);
    assert_eq!(
        row["markers"],
        json!([{"marker": "HLA-B*58:01", "present": false}]),
        "{row}"
    );
    assert_eq!(row["actionable"], false, "B*27:05 changes no CPIC guidance: {row}");

    // the control: the drug marker itself, once present, frames the box
    for f in found.findings.iter_mut().chain(&mut found.hla_rows) {
        if f["value"]["marker"] == "HLA-B*58:01" {
            f["value"] = json!({"marker": "HLA-B*58:01", "present": true});
            f["call_state"] = json!("alt");
        }
    }
    assert_eq!(hla_b(&pgx_grid(&found, None))["actionable"], true);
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
    assert!(
        found.withheld_minor > 0,
        "the CFTR carrier result is withheld for a minor"
    );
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

/// A file whose only HLA-B result is about a disease holds no call of the pharmacogene HLA-B. A hidden one does not
/// read as a withheld drug result, and the answer for the gene is the same with the finding shown or hidden.
#[tokio::test]
async fn a_disease_marker_is_no_withheld_call_and_no_call() -> R {
    for level in ["normal", "sensitive"] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut facts = synthetic::alex_facts();
        let b = fact_mut(&mut facts, "HLA-B");
        b["id"] = json!(fact_id("hla", "HLA-B", "HLA-B*27:05"));
        b["value"] = json!({"marker": "HLA-B*27:05", "present": true, "call_state": "alt"});
        b["drug_guidance"] = json!([]);
        b["evidence"]["level"] = json!("E3");
        b["sensitivity"] = json!({"level": level, "reason": "test"});
        e.seed(&mut c, "alex", &facts, &[]).await?;
        let gate = Gate::new(false, false);
        let found = list_findings_typed(&mut c, e.profile("alex"), &gate, &e4()).await?;
        let grid = pgx_grid(&found, None);
        let row = grid.iter().find(|r| r["gene"] == "HLA-B").cloned().unwrap_or_default();
        assert_eq!(row["status"], "not_assessed", "{level}: {row}");
        // at E1 the evidence level hides it too: still no drug result
        let strict = FindingsQuery {
            min_evidence: Some("E1"),
            gene: Some("HLA-B"),
            ..FindingsQuery::default()
        };
        let found = list_findings_typed(&mut c, e.profile("alex"), &gate, &strict).await?;
        assert!(found.withheld_genes.is_empty(), "{level}: {:?}", found.withheld_genes);
        assert!(!found.not_assessed.is_empty(), "{level}: the gene has no drug call");
    }
    Ok(())
}

/// A marker such as DQ2.5 names the disease, and a structural variant says where the gene is broken. A finding that
/// the sensitive switch or the minor rule hides tells neither, in the list or in the grid.
#[tokio::test]
async fn a_hidden_result_tells_neither_its_marker_nor_its_variant() -> R {
    for level in ["sensitive", "adult_onset"] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut facts = synthetic::alex_facts();
        if let Some(f) = facts["facts"].as_array_mut() {
            f.push(json!({
                "id": fact_id("hla", "HLA-DQB1", "HLA-DQ2.5"), "category": "hla", "gene": "HLA-DQB1",
                "value": {"alleles": ["HLA-DQA1*05:01", "HLA-DQB1*02:01"], "marker": "HLA-DQ2.5", "present": true,
                          "call_state": "alt"},
                "summary": "Made up.",
                "evidence": {"level": "E2", "native": "synthetic"},
                "confidence": {"level": "medium", "basis": "synthetic"},
                "sensitivity": {"level": level},
            }));
        }
        let cn = "ga4gh:CN.synthetic-brca2-del";
        facts["structural_facts"] = json!([{
            "id": fact_id("monogenic_pathogenic", "BRCA2", cn), "category": "monogenic_pathogenic", "gene": "BRCA2",
            "variants": [{"chrom": "chr13", "pos": 32_340_300, "end": 32_340_900, "ref": "N", "alt": "<DEL>",
                          "sv_type": "DEL", "copy_number": 1, "vrs_id": cn,
                          "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
            "summary": "Made up.",
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": level},
        }]);
        e.seed(&mut c, "alex", &facts, &[]).await?;
        // (the sensitive switch, a minor, whether the reader sees the two results)
        for (switch, minor, open) in [(true, false, true), (false, false, false), (true, true, false)] {
            let gate = Gate::new(switch, minor);
            let found = list_findings_typed(&mut c, e.profile("alex"), &gate, &e4()).await?;
            let read = format!(
                "{} {} {:?}",
                serde_json::to_string(&found)?,
                json!(pgx_grid(&found, None)),
                found.hla_rows
            );
            for text in ["DQ2.5", "32340300"] {
                assert_eq!(
                    read.contains(text),
                    open,
                    "{level}, switch {switch}, minor {minor}: {text}"
                );
            }
        }
    }
    Ok(())
}
