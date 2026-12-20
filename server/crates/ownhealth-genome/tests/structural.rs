//! A structural-variant carrier finding (rule 10), sent in `structural_facts`, imports, keeps its copy-number key, and reaches the
//! couple carrier screen like any other carrier finding. Made-up positions and ids.

mod common;

use common::{R, env};
use ownhealth_genome::couple::{join, load_person};
use ownhealth_genome::{Gate, fact_id, synthetic};
use serde_json::{Value, json};

fn smn1_deletion(cn: &str) -> Value {
    json!({
        "id": fact_id("carrier", "SMN1", cn),
        "category": "carrier",
        "gene": "SMN1",
        "variants": [{"chrom": "chr5", "pos": 70951940, "end": 70952100, "ref": "N", "alt": "<DEL>",
                      "sv_type": "DEL", "copy_number": 1, "vrs_id": cn,
                      "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
        "condition": {"name": "Spinal muscular atrophy", "inheritance": "AR"},
        "summary": "One copy of SMN1 exon 7 (synthetic).",
        "evidence": {"level": "E1", "native": "copy-number call (synthetic)"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

fn with(mut doc: Value, fact: Value) -> Value {
    doc["structural_facts"] = json!([fact]);
    doc
}

#[tokio::test]
async fn two_smn1_deletion_carriers_show_on_the_couple_screen() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let cn = "ga4gh:CN.synthetic-smn1-exon7-del";
    let (_, summary) = e
        .seed(&mut c, "alex", &with(synthetic::alex_facts(), smn1_deletion(cn)), &[])
        .await?;
    assert!(summary.accepted > 0);
    e.seed(&mut c, "sam", &with(synthetic::sam_facts(), smn1_deletion(cn)), &[])
        .await?;

    let alex = load_person(&mut c, e.profile("alex"), "Alex").await?;
    let carried = alex.carried.get("SMN1").cloned().unwrap_or_default();
    assert!(carried.variants.contains(cn), "{:?}", carried.variants);
    assert_eq!(carried.inheritance, "AR");
    let sam = load_person(&mut c, e.profile("sam"), "Sam").await?;
    let open = Gate::new(true, false);
    let couple = join(&alex, &sam, &open, &open, "en")?;
    let row = couple
        .rows
        .iter()
        .find(|r| r["gene"] == "SMN1")
        .cloned()
        .unwrap_or_default();
    // Both partners carry the deletion. Sam's file is a clinical exome VCF, which the couple screen does
    // not count as confirming (a WGS, WES or long-read call, or a reviewed finding, does), so the row names
    // both carriers without the 1 in 4 figure.
    assert_eq!(row["kind"], "ar_both_unconfirmed", "{row}");
    assert_eq!(row["a"]["state"], "carrier");
    assert_eq!(row["a"]["confirmed"], true);
    assert_eq!(row["b"]["state"], "carrier");
    assert_eq!(row["b"]["confirmed"], false);
    assert_eq!(row["risk"], Value::Null);
    Ok(())
}

/// An OwnHealth that predates `structural_facts` skips them but records the whole file's hash. Once
/// upgraded, importing the same file again reads the structural findings it never read, instead of
/// answering that the file is already imported. Simulated by removing the structural row.
#[tokio::test]
async fn a_file_read_before_structural_facts_existed_is_read_again_for_them() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let cn = "ga4gh:CN.synthetic-smn1-exon7-del";
    let doc = with(synthetic::alex_facts(), smn1_deletion(cn));
    let fid = doc["structural_facts"][0]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    e.seed(&mut c, "alex", &doc, &[]).await?;
    let gone = sqlx::query("delete from genome_finding where profile_id = $1 and fact_id = $2")
        .bind(e.profile("alex"))
        .bind(&fid)
        .execute(&mut *c)
        .await?;
    assert_eq!(gone.rows_affected(), 1);
    let before = load_person(&mut c, e.profile("alex"), "Alex").await?;
    assert!(!before.carried.contains_key("SMN1"));

    let (_, summary) = e.seed(&mut c, "alex", &doc, &[]).await?;
    assert_eq!(summary.accepted, 1, "{summary:?}");
    assert_eq!(
        summary.reasons.get("structural_facts_read_late"),
        Some(&1),
        "{summary:?}"
    );
    assert!(!summary.reasons.contains_key("duplicate_facts_file"), "{summary:?}");
    let alex = load_person(&mut c, e.profile("alex"), "Alex").await?;
    assert!(alex.carried.get("SMN1").is_some_and(|s| s.variants.contains(cn)));
    // Read once: the next import of the same bytes is a plain duplicate again.
    let (_, again) = e.seed(&mut c, "alex", &doc, &[]).await?;
    assert_eq!(again.reasons.get("duplicate_facts_file"), Some(&1), "{again:?}");
    Ok(())
}
