//! Two files of one person give the same phenotype, with scores that may differ. All data is made up.

use ownhealth_core::access::all_scopes;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{FindingsQuery, Gate, fact_id, list_findings, synthetic};
use ownhealth_rules::check_drug;
use serde_json::{Value, json};

type R = anyhow::Result<()>;

fn file(gene: &str, drug: &str, score: Option<f64>, level: &str, text: Option<&str>, version: &str) -> Value {
    let mut value = json!({"phenotype": "Intermediate Metabolizer", "call_state": "alt"});
    if let Some(score) = score {
        value["activity_score"] = json!(score);
    }
    let guidance = text.map(|t| {
        json!({"drug": drug, "source": "DPWG", "level": "A", "recommendation": t, "phenotype": "Intermediate Metabolizer"})
    });
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!(format!("TEXT-{version}"));
    doc["provenance"]["db_versions"]["cpic"] = json!(version);
    doc["facts"] = json!([{
        "id": fact_id("pgx", gene, gene), "category": "pgx", "gene": gene, "value": value,
        "summary": "Synthetic.", "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": level, "basis": "synthetic"}, "sensitivity": {"level": "normal"},
        "drug_guidance": guidance.into_iter().collect::<Vec<_>>(),
    }]);
    doc
}

async fn probe(gene: &str, drug: &str, scores: [f64; 2]) -> R {
    let [one, two] = scores.map(Some);
    let mut wrong = Vec::new();
    for (case, shown, other) in [
        ("another score", one, two),
        ("another score, the other way round", two, one),
        ("the other gives no score", one, None),
        ("only the other gives a score", None, two),
        ("CONTROL the same score", one, one),
        ("CONTROL no score", None, None),
    ] {
        for own_text in [Some("Own text"), None] {
            for shown_first in [true, false] {
                let docs = [
                    file(gene, drug, shown, "high", own_text, "2026-09"),
                    file(gene, drug, other, "medium", Some("Other text"), "2026-12"),
                ];
                let db = TestDb::new().await?;
                let dir = tempfile::tempdir()?;
                let blobs = BlobStore::new(dir.path())?;
                let mut c = db.pool.acquire().await?;
                let fam = create_rivera_family(&mut c, "Rivera").await?;
                let alex = fam.profile("alex");
                for at in if shown_first { [0, 1] } else { [1, 0] } {
                    let name = "genome-facts.json";
                    synthetic::seed_genome(&mut c, &blobs, fam.household_id, alex, &docs[at], &[], name, None).await?;
                }
                let q = FindingsQuery {
                    gene: Some(gene),
                    ..Default::default()
                };
                let list = list_findings(&mut c, alex, &Gate::new(false, false), &q).await?;
                let out = check_drug(&mut c, alex, drug, &all_scopes(), "en", None).await?;
                let f = &list["findings"][0];
                assert_eq!(f["activity_score"].as_f64(), shown, "{case}: {list}");
                let texts: Vec<&Value> = out["guidance"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|g| g["source"] == "DPWG")
                    .collect();
                let takes = [
                    ("list", f["drug_guidance"].to_string().contains("Other text")),
                    ("drug check", json!(texts).to_string().contains("Other text")),
                ];
                println!(
                    "PROBE {drug} | {case} | own text {} | shown first {shown_first} | {takes:?} | list src {} version {} text {} | drug check results {} texts {}",
                    own_text.is_some(),
                    f["src"],
                    f["guidance_cpic_version"],
                    f["drug_guidance"],
                    out["pgx"],
                    json!(texts)
                );
                for (reader, takes) in takes {
                    if takes != case.starts_with("CONTROL") {
                        wrong.push(format!(
                            "{reader}: {case}, own text {}, shown first {shown_first}",
                            own_text.is_some()
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{drug}: {} wrong: {wrong:#?}", wrong.len());
    Ok(())
}

#[tokio::test]
async fn codeine() -> R {
    probe("CYP2D6", "codeine", [1.0, 0.5]).await
}

#[tokio::test]
async fn phenytoin() -> R {
    probe("CYP2C9", "phenytoin", [1.0, 1.5]).await
}
