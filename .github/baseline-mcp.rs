//! The agent tool gives the answer of the drug check page for the four drugs with an HLA marker. The page shows what
//! `ownhealth_rules::check_drug` returns. All data is made up.

mod common;

use common::*;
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
