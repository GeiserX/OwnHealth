//! An HLA gene has a row per tested marker, and a drug is tied to one marker of the gene. The drug check answers
//! with that one, whatever other markers the file holds. All data is made up.

use ownhealth_core::access::all_scopes;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, synthetic};
use ownhealth_rules::check_drug;
use serde_json::{Value, json};

type R = anyhow::Result<()>;

fn id(marker: &str) -> String {
    fact_id("hla", "HLA-B", marker)
}

fn hla(marker: &str, present: bool) -> Value {
    json!({
        "id": id(marker),
        "category": "hla",
        "gene": "HLA-B",
        "value": {
            "alleles": [],
            "marker": marker,
            "present": present,
            "call_state": if present { "alt" } else { "ref" },
        },
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "medium", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

fn cyp(state: &str) -> Value {
    json!({
        "id": fact_id("pgx", "CYP2C9", "CYP2C9"), "category":"pgx", "gene":"CYP2C9",
        "value":{"phenotype":"Poor Metabolizer", "activity_score":0.5, "call_state":state},
        "summary":"Synthetic.", "evidence":{"level":"E1","native":"synthetic"},
        "confidence":{"level":"medium","basis":"synthetic"}, "sensitivity":{"level":"normal"}
    })
}

async fn seed(
    c: &mut sqlx::PgConnection,
    blobs: &BlobStore,
    fam: &ownhealth_core::demo::Family,
    slug: &str,
    sample: &str,
    fact: &Value,
) -> R {
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!(format!("{slug}-{sample}"));
    doc["facts"] = json!([fact]);
    synthetic::seed_genome(
        c,
        blobs,
        fam.household_id,
        fam.profile(slug),
        &doc,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn review_unread_and_missing_cyp2c9_are_no_result() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    for (slug, first, second) in [
        ("alex", cyp("no_call"), hla("HLA-B*15:02", false)),
        ("sam", hla("HLA-B*15:02", false), cyp("no_call")),
    ] {
        for (sample, fact) in [("CP-1", first), ("CP-2", second)] {
            seed(&mut c, &blobs, &fam, slug, sample, &fact).await?;
            let out = check_drug(&mut c, fam.profile(slug), "phenytoin", &all_scopes(), "en", None).await?;
            assert!(out["not_assessed"].to_string().contains("CYP2C9: no genome finding"));
            if slug == "alex" && sample == "CP-1" {
                assert_eq!(out["guidance"], json!([]));
            } else {
                assert_eq!(out["guidance"][0]["recommendation_id"], 8610074, "{out}");
                assert_eq!(out["guidance"][1]["recommendation_id"], 8610094);
            }
        }
    }
    Ok(())
}
