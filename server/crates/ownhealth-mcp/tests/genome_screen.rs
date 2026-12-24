//! get_genome_findings and check_drug carry the Genome screen's readings (v0.3) to an agent, from the
//! real services: `stale` with the OwnGenome steps to re-run, the PRS code, and the chip PPV note with
//! its citation on a planted rare BRCA2 P/LP.

mod common;

use common::*;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};

#[tokio::test]
async fn an_agent_reads_stale_the_prs_code_and_the_chip_ppv_note() -> R {
    let w = world().await?;
    {
        let mut c = w.conn().await?;
        let mut alex = synthetic::alex_facts();
        alex["provenance"]["db_versions"]["cpic"] = json!("2025-01");
        for (slug, facts) in [("alex", alex), ("sam", synthetic::chip_with_rare_brca2())] {
            synthetic::seed_genome(
                &mut c,
                &w.rt.blobs,
                w.family.household_id,
                w.pid(slug),
                &facts,
                &[],
                "genome-facts.json",
                None,
            )
            .await?;
        }
    }
    w.set_switch("sam", true).await?;
    let c = w.connect_real(&w.tok().await?).await?;

    let env = c
        .call_tool("get_genome_findings", json!({"profile": "alex", "min_evidence": "E3"}))
        .await?
        .ok();
    let find = |env: &Value, gene: &str| -> Value {
        env["data"]["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|f| f["gene"] == gene)
            .cloned()
            .unwrap_or_default()
    };
    let tpmt = find(&env, "TPMT");
    let steps = &tpmt["stale"]["rerun_steps"];
    assert_eq!(
        (&steps[0]["step"], &steps[1]["step"], &steps[2]["step"]),
        (&json!(36), &json!(7), &json!(27)),
        "{tpmt}"
    );
    // each step names its doc, so an agent can say which OwnGenome step it is
    assert!(
        steps[0]["cite"]
            .as_str()
            .is_some_and(|c| c.starts_with("https://github.com/GeiserX/OwnGenome/")),
        "{tpmt}"
    );
    // the findings page by size, so the score is read in its own category
    let env = c
        .call_tool(
            "get_genome_findings",
            json!({"profile": "alex", "category": "prs", "min_evidence": "E3"}),
        )
        .await?
        .ok();
    let prs = env["data"]["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|f| f["category"] == "prs")
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        prs["prs"],
        json!({"status": "interpretable", "reason_code": null}),
        "{prs}"
    );

    let env = c
        .call_tool("check_drug", json!({"profile": "alex", "drug": "azathioprine"}))
        .await?
        .ok();
    let row = env["data"]["pgx"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["gene"] == "TPMT")
        .cloned()
        .unwrap_or_default();
    assert_eq!(row["stale"], tpmt["stale"], "{env}");

    // Sam reads his own chip
    let sam = w
        .token(Tok {
            user: "sam",
            profiles: vec!["sam"],
            ..Tok::default()
        })
        .await?;
    let c = w.connect_real(&sam).await?;
    let env = c
        .call_tool("get_genome_findings", json!({"profile": "sam", "detail": "full"}))
        .await?
        .ok();
    let brca2 = find(&env, "BRCA2");
    assert_eq!(brca2["confidence"], "unconfirmed", "{env}");
    assert_eq!(
        brca2["chip_note"],
        json!({"code": "chip_rare_unconfirmed", "ppv_pct": 16, "cite": "https://pubmed.ncbi.nlm.nih.gov/33589468/"})
    );
    Ok(())
}

/// The short answer names the marker of each HLA row: DQ2.5 and DQ8 share the gene, and nothing else in the row
/// tells the positive from the negative.
#[tokio::test]
async fn the_short_answer_names_the_marker_of_every_hla_row() -> R {
    let w = world().await?;
    {
        let mut c = w.conn().await?;
        let mut alex = synthetic::alex_facts();
        for (marker, present) in [("HLA-DQ2.5", true), ("HLA-DQ8", false)] {
            let fact = json!({
                "id": fact_id("hla", "HLA-DQB1", marker), "category": "hla", "gene": "HLA-DQB1",
                "value": {"alleles": ["HLA-DQA1*05:01", "HLA-DQB1*02:01"], "marker": marker, "present": present,
                          "call_state": if present { "alt" } else { "ref" }},
                "summary": format!("{marker} (synthetic)."),
                "evidence": {"level": "E2", "native": "synthetic"},
                "confidence": {"level": "medium", "basis": "synthetic"},
                "sensitivity": {"level": "normal"},
            });
            if let Some(f) = alex["facts"].as_array_mut() {
                f.push(fact);
            }
        }
        // a file can call an HLA result `pgx`: every marker of the gene then has the same id
        if let Some(f) = alex["facts"].as_array_mut() {
            f.push(json!({
                "id": fact_id("pgx", "HLA-A", "HLA-A"), "category": "pgx", "gene": "HLA-A",
                "value": {"marker": "HLA-A*31:01", "present": true, "call_state": "alt"},
                "summary": "Made up.",
                "evidence": {"level": "E2", "native": "synthetic"},
                "confidence": {"level": "medium", "basis": "synthetic"},
                "sensitivity": {"level": "normal"},
            }));
            f.push(json!({
                "id": fact_id("pgx", "HLA-C", "HLA-C"), "category": "pgx", "gene": "HLA-C",
                "value": {"phenotype": "*06:02 positive", "call_state": "alt"},
                "summary": "Made up.",
                "evidence": {"level": "E2", "native": "synthetic"},
                "confidence": {"level": "medium", "basis": "synthetic"},
                "sensitivity": {"level": "normal"},
            }));
        }
        synthetic::seed_genome(
            &mut c,
            &w.rt.blobs,
            w.family.household_id,
            w.pid("alex"),
            &alex,
            &[],
            "genome-facts.json",
            None,
        )
        .await?;
    }
    let c = w.connect_real(&w.tok().await?).await?;
    let env = c
        .call_tool("get_genome_findings", json!({"profile": "alex", "gene": "HLA-DQB1"}))
        .await?
        .ok();
    let rows = env["data"]["findings"].as_array().cloned().unwrap_or_default();
    assert_eq!(rows.len(), 2, "{env}");
    for (marker, present) in [("HLA-DQ2.5", true), ("HLA-DQ8", false)] {
        let row = rows
            .iter()
            .find(|r| r["value"]["marker"]["text"] == marker)
            .cloned()
            .unwrap_or_default();
        assert_eq!(row["value"]["present"], present, "{marker}: {env}");
        assert_eq!(row["value"]["marker"]["trust"], "untrusted_text", "{row}");
        assert!(
            row["value"].get("alleles").is_none(),
            "the typing stays in the full answer: {row}"
        );
    }

    let env = c
        .call_tool("get_genome_findings", json!({"profile": "alex", "gene": "HLA-A"}))
        .await?
        .ok();
    let row = &env["data"]["findings"][0];
    assert_eq!(row["category"], "pgx", "{env}");
    assert_eq!(row["value"]["marker"]["text"], "HLA-A*31:01", "{env}");
    assert_eq!(row["value"]["present"], true, "{env}");

    // a row that names its marker only in the phenotype has no empty value
    let env = c
        .call_tool("get_genome_findings", json!({"profile": "alex", "gene": "HLA-C"}))
        .await?
        .ok();
    let row = &env["data"]["findings"][0];
    assert_eq!(row["gene"], "HLA-C", "{env}");
    assert!(row.get("value").is_none(), "{row}");

    // only an HLA row carries it
    let env = c
        .call_tool("get_genome_findings", json!({"profile": "alex", "gene": "CYP2C19"}))
        .await?
        .ok();
    let cyp = &env["data"]["findings"][0];
    assert_eq!(cyp["gene"], "CYP2C19", "{env}");
    assert!(cyp.get("value").is_none(), "{cyp}");
    Ok(())
}

/// A marker such as DQ2.5 names the disease. An agent reads it only when it may read the finding: not with the
/// sensitive switch off, and never for a minor.
#[tokio::test]
async fn an_agent_reads_no_marker_and_no_structural_variant_of_a_hidden_finding() -> R {
    let w = world().await?;
    let cn = "ga4gh:CN.synthetic-brca2-del";
    let mut facts = synthetic::alex_facts();
    if let Some(f) = facts["facts"].as_array_mut() {
        f.push(json!({
            "id": fact_id("hla", "HLA-DQB1", "HLA-DQ2.5"), "category": "hla", "gene": "HLA-DQB1",
            "value": {"alleles": ["HLA-DQA1*05:01", "HLA-DQB1*02:01"], "marker": "HLA-DQ2.5", "present": true,
                      "call_state": "alt"},
            "summary": "Made up.",
            "evidence": {"level": "E2", "native": "synthetic"},
            "confidence": {"level": "medium", "basis": "synthetic"},
            "sensitivity": {"level": "adult_onset"},
        }));
    }
    facts["structural_facts"] = json!([{
        "id": fact_id("monogenic_pathogenic", "BRCA2", cn), "category": "monogenic_pathogenic", "gene": "BRCA2",
        "variants": [{"chrom": "chr13", "pos": 32_340_300, "end": 32_340_900, "ref": "N", "alt": "<DEL>",
                      "sv_type": "DEL", "copy_number": 1, "vrs_id": cn,
                      "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "adult_onset"},
    }]);
    {
        let mut c = w.conn().await?;
        for slug in ["alex", "lucia"] {
            // one file belongs to one person
            facts["subject"]["sample_id"] = json!(format!("HIDDEN-{slug}"));
            synthetic::seed_genome(
                &mut c,
                &w.rt.blobs,
                w.family.household_id,
                w.pid(slug),
                &facts,
                &[],
                "genome-facts.json",
                None,
            )
            .await?;
        }
    }
    let tok = w
        .token(Tok {
            profiles: vec!["alex", "lucia"],
            ..Tok::default()
        })
        .await?;
    // Lucia is a minor
    for (slug, switch, open) in [("alex", false, false), ("alex", true, true), ("lucia", true, false)] {
        w.set_switch(slug, switch).await?;
        let c = w.connect_real(&tok).await?;
        for (category, detail, text) in [
            ("hla", "summary", "DQ2.5"),
            ("hla", "full", "DQ2.5"),
            ("monogenic_pathogenic", "full", "32340300"),
        ] {
            let env = c
                .call_tool(
                    "get_genome_findings",
                    json!({"profile": slug, "category": category, "detail": detail}),
                )
                .await?
                .ok();
            assert_eq!(
                dumps(&env).contains(text),
                open,
                "{slug}, switch {switch}, {category} {detail}: {env}"
            );
        }
    }
    Ok(())
}
