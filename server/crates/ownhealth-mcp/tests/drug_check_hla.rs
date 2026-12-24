//! The agent tool gives the answer of the drug check page for the four drugs with an HLA marker. The page shows what
//! `ownhealth_rules::check_drug` returns. All data is made up.

mod common;

use common::*;
use ownhealth_core::access::all_scopes;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};

fn hla(marker: &str, present: bool) -> Value {
    let gene = marker.split('*').next().unwrap_or_default();
    json!({
        "id": fact_id("hla", gene, marker),
        "category": "hla",
        "gene": gene,
        "value": {"alleles": [], "marker": marker, "present": present,
                  "call_state": if present { "alt" } else { "ref" }},
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "medium", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

#[tokio::test]
async fn an_agent_gets_the_answer_of_the_drug_check_page() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let pid = w.pid("alex");
    // HLA-A*31:01 is not in the files, and they disagree on HLA-B*58:01
    let first = [("HLA-B*15:02", true), ("HLA-B*57:01", false), ("HLA-B*58:01", true)];
    for (n, markers) in [&first[..], &[("HLA-B*58:01", false)][..]].iter().enumerate() {
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(format!("HM-{n}"));
        doc["facts"] = markers.iter().map(|(m, present)| hla(m, *present)).collect();
        let name = "genome-facts.json";
        synthetic::seed_genome(&mut c, &w.rt.blobs, w.family.household_id, pid, &doc, &[], name, None).await?;
    }
    drop(c);
    let agent = w.connect_real(&w.tok().await?).await?;
    for (drug, marker, disagree) in [
        ("abacavir", "HLA-B*57:01 negative", false),
        ("allopurinol", "HLA-B*58:01 positive", true),
        ("carbamazepine", "HLA-B*15:02 positive", false),
        ("phenytoin", "HLA-B*15:02 positive", false),
    ] {
        let mut c = w.conn().await?;
        let page = ownhealth_rules::check_drug(&mut c, pid, drug, &all_scopes(), "en", None).await?;
        drop(c);
        let env = agent
            .call_tool("check_drug", json!({"profile": "alex", "drug": drug}))
            .await?
            .ok();
        assert!(
            page["pgx"]
                .as_array()
                .is_some_and(|p| p.iter().any(|p| p["phenotype"] == marker)),
            "{page}"
        );
        assert!(page["guidance"].as_array().is_some_and(|g| !g.is_empty()), "{page}");
        assert_eq!(env["data"]["pgx"], page["pgx"], "{drug}");
        assert_eq!(env["data"]["guidance"], page["guidance"], "{drug}");
        for part in ["not_assessed", "limitations"] {
            let told = env[part].as_array().cloned().unwrap_or_default();
            for line in page[part].as_array().into_iter().flatten() {
                assert!(told.contains(line), "{drug} {part}: {line} is not in {told:?}");
            }
        }
        let says = env["limitations"].to_string().contains("disagree on HLA-B*58:01");
        assert_eq!(says, disagree, "{drug}: {}", env["limitations"]);
    }
    Ok(())
}

#[tokio::test]
async fn an_agent_and_the_page_agree_on_low_confidence_hla() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let pid = w.pid("alex");
    let mut low_neg = hla("HLA-B*58:01", false);
    low_neg["confidence"]["level"] = json!("low");
    let mut low_pos = hla("HLA-B*57:01", true);
    low_pos["confidence"]["level"] = json!("low");
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("HM-LOW");
    doc["facts"] = json!([low_neg, low_pos]);
    synthetic::seed_genome(
        &mut c,
        &w.rt.blobs,
        w.family.household_id,
        pid,
        &doc,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    drop(c);
    let agent = w.connect_real(&w.tok().await?).await?;
    for (drug, has_guidance) in [("allopurinol", false), ("abacavir", true)] {
        let mut c = w.conn().await?;
        let page = ownhealth_rules::check_drug(&mut c, pid, drug, &all_scopes(), "en", None).await?;
        drop(c);
        let env = agent
            .call_tool("check_drug", json!({"profile": "alex", "drug": drug}))
            .await?
            .ok();
        assert_eq!(
            page["guidance"].as_array().is_some_and(|g| !g.is_empty()),
            has_guidance,
            "{drug}: {page}"
        );
        assert_eq!(env["data"]["pgx"], page["pgx"], "{drug}");
        assert_eq!(env["data"]["guidance"], page["guidance"], "{drug}");
        for part in ["not_assessed", "limitations"] {
            let told = env[part].as_array().cloned().unwrap_or_default();
            for line in page[part].as_array().into_iter().flatten() {
                assert!(told.contains(line), "{drug} {part}: {line} is not in {told:?}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn review_full_findings_never_copy_unread_or_withheld_guidance() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let visible = hla("HLA-B*58:01", true);
    let mut unread = hla("HLA-B*58:01", false);
    unread["confidence"]["level"] = json!("low");
    unread["value"]["call_state"] = json!("no_call");
    unread["drug_guidance"] =
        json!([{"drug":"allopurinol","level":"A","source":"DPWG","recommendation":"Excluded text"}]);
    let mut hidden = unread.clone();
    hidden["sensitivity"]["level"] = json!("sensitive");
    for (slug, files) in [
        ("alex", [&visible, &hidden, &unread]),
        ("sam", [&unread, &hidden, &visible]),
    ] {
        for (n, fact) in files.into_iter().enumerate() {
            let mut doc = synthetic::sam_facts();
            doc["subject"]["sample_id"] = json!(format!("FULL-{slug}-{n}"));
            doc["facts"] = json!([fact]);
            synthetic::seed_genome(
                &mut c,
                &w.rt.blobs,
                w.family.household_id,
                w.pid(slug),
                &doc,
                &[],
                "genome-facts.json",
                None,
            )
            .await?;
        }
    }
    drop(c);
    for slug in ["alex", "sam"] {
        let token = w
            .token(Tok {
                user: slug,
                profiles: vec![slug],
                ..Tok::default()
            })
            .await?;
        let client = w.connect_real(&token).await?;
        let env = client
            .call_tool(
                "get_genome_findings",
                json!({"profile":slug,"gene":"HLA-B","detail":"full"}),
            )
            .await?
            .ok();
        assert_eq!(env["data"]["findings"][0]["drug_guidance"], json!([]), "{env}");
        assert!(!env.to_string().contains("Excluded text"));
        let drug = client
            .call_tool("check_drug", json!({"profile":slug,"drug":"allopurinol"}))
            .await?
            .ok();
        assert_eq!(drug["data"]["guidance"][0]["recommendation_id"], 8608486, "{drug}");
        assert!(!drug.to_string().contains("Excluded text"));
    }
    Ok(())
}

/// One result of a gene, as a file gives it.
fn pgx(gene: &str, diplotype: &str, phenotype: &str, score: Option<f64>, confidence: &str) -> Value {
    let mut fact = json!({
        "id": fact_id("pgx", gene, gene),
        "category": "pgx",
        "gene": gene,
        "value": {"diplotype": diplotype, "phenotype": phenotype, "call_state": "alt"},
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": confidence, "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    });
    if let Some(score) = score {
        fact["value"]["activity_score"] = json!(score);
    }
    fact
}

/// The results differ and so do the CPIC texts.
#[tokio::test]
async fn an_agent_and_the_page_agree_when_pgx_files_disagree() -> R {
    // one result that changes the dose, and one that leads to the usual-dose text for one population
    for (diplotype, phenotype) in [("*2/*2", "Poor Metabolizer"), ("*1/*17", "Rapid Metabolizer")] {
        let normal = pgx("CYP2C19", "*1/*1", "Normal Metabolizer", None, "high");
        let other = pgx("CYP2C19", diplotype, phenotype, None, "medium");
        for files in [[&normal, &other], [&other, &normal]] {
            page_and_agent_agree("clopidogrel", files, "the CPIC text is not the same for every result").await?;
        }
    }
    Ok(())
}

/// The results differ, but the CPIC text is the same.
#[tokio::test]
async fn an_agent_and_the_page_agree_when_two_results_lead_to_one_text() -> R {
    let two = pgx("CYP2D6", "*1/*1", "Normal Metabolizer", Some(2.0), "high");
    let less = pgx("CYP2D6", "*1/*9", "Normal Metabolizer", Some(1.5), "medium");
    for files in [[&two, &less], [&less, &two]] {
        page_and_agent_agree("codeine", files, "lead to the same CPIC text").await?;
    }
    Ok(())
}

/// Both answers show the two results with their sources, name the disagreement and say `note`.
async fn page_and_agent_agree(drug: &str, files: [&Value; 2], note: &str) -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let pid = w.pid("alex");
    for (n, fact) in files.iter().enumerate() {
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(format!("HM-PGX-{n}"));
        doc["facts"] = json!([*fact]);
        synthetic::seed_genome(
            &mut c,
            &w.rt.blobs,
            w.family.household_id,
            pid,
            &doc,
            &[],
            "genome-facts.json",
            None,
        )
        .await?;
    }
    drop(c);
    let agent = w.connect_real(&w.tok().await?).await?;
    let mut c = w.conn().await?;
    let page = ownhealth_rules::check_drug(&mut c, pid, drug, &all_scopes(), "en", None).await?;
    drop(c);
    let env = agent
        .call_tool("check_drug", json!({"profile": "alex", "drug": drug}))
        .await?
        .ok();
    assert_eq!(page["pgx"].as_array().map(Vec::len), Some(2), "{page}");
    assert_ne!(page["pgx"][0]["src"], page["pgx"][1]["src"], "{page}");
    assert_eq!(env["data"]["pgx"], page["pgx"]);
    assert_eq!(env["data"]["guidance"], page["guidance"]);
    for part in ["not_assessed", "limitations"] {
        let told = env[part].as_array().cloned().unwrap_or_default();
        for line in page[part].as_array().into_iter().flatten() {
            assert!(told.contains(line), "{part}: {line} is not in {told:?}");
        }
    }
    let gene = files[0]["gene"].as_str().unwrap_or_default();
    for text in [format!("disagree on {gene}").as_str(), note] {
        assert!(env["limitations"].to_string().contains(text), "{text}: {env}");
    }
    Ok(())
}

/// The drug check reads the genome at the instant the agent asks for, as the source rule does. Between a withdrawal
/// and a restore on one day, the withdrawn result is in no part of the answer: the list of parts that were not
/// assessed cites no source, so nothing could take its phenotype out afterwards (#623).
#[tokio::test]
async fn an_agent_reads_no_word_of_a_result_withdrawn_at_that_instant() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let pid = w.pid("alex");
    // no CPIC row for phenytoin has this score, so the check names the gene and its phenotype in a sentence
    let odd = pgx("CYP2C9", "*1/*3", "Intermediate Metabolizer", Some(0.7), "high");
    let imported = "2026-06-01T08:00:00Z".parse()?;
    for (n, fact) in [&hla("HLA-B*15:02", true), &odd].into_iter().enumerate() {
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(format!("HM-DAY-{n}"));
        doc["facts"] = json!([fact]);
        let (blobs, home) = (&w.rt.blobs, w.family.household_id);
        synthetic::seed_genome(&mut c, blobs, home, pid, &doc, &[], "genome-facts.json", Some(imported)).await?;
    }
    let src: String = sqlx::query_scalar(
        "select src_id from genome_finding where profile_id = $1 and fact_id = $2 and gene = 'CYP2C9'",
    )
    .bind(pid)
    .bind(odd["id"].as_str())
    .fetch_one(&mut *c)
    .await?;
    sqlx::query(
        "insert into genome_finding_withdrawal (profile_id, fact_id, reason, withdrawn_at, restored_at) \
         values ($1, $2, 'Synthetic', '2026-06-10T10:00:00Z', '2026-06-10T14:00:00Z')",
    )
    .bind(pid)
    .bind(odd["id"].as_str())
    .execute(&mut *c)
    .await?;
    drop(c);
    let agent = w.connect_real(&w.tok().await?).await?;
    for (at, on_file) in [
        ("2026-06-09T12:00:00Z", true),
        ("2026-06-10T09:00:00Z", true),
        ("2026-06-10T12:00:00Z", false),
        ("2026-06-10T15:00:00Z", true),
    ] {
        let env = agent
            .call_tool(
                "check_drug",
                json!({"profile": "alex", "drug": "phenytoin", "as_of": at}),
            )
            .await?
            .ok();
        assert!(
            env["data"]["guidance"].as_array().is_some_and(|g| !g.is_empty()),
            "{at}: the HLA-B warning stays: {env}"
        );
        assert_eq!(
            env["data"].to_string().contains(&src),
            on_file,
            "{at}, the source: {env}"
        );
        let says = env["not_assessed"].to_string();
        let named =
            says.contains("CYP2C9: no CPIC recommendation text in the snapshot matches Intermediate Metabolizer");
        assert_eq!(named, on_file, "{at}, the sentence: {says}");
        assert_eq!(
            env.to_string().contains("Intermediate Metabolizer"),
            on_file,
            "{at}: {env}"
        );
    }
    Ok(())
}
