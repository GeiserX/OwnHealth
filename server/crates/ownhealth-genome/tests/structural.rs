//! A structural-variant carrier finding (rule 10), sent in `structural_facts`, imports, keeps its copy-number key, and reaches the
//! couple carrier screen like any other carrier finding. Made-up positions and ids.

mod common;

use common::{R, env};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_genome::couple::{join, load_person, text};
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

    let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    let carried = alex.carried.get("SMN1").cloned().unwrap_or_default();
    assert!(carried.variants.contains(cn), "{:?}", carried.variants);
    assert_eq!(carried.inheritance, "AR");
    let sam = load_person(&mut c, &e.blobs, e.profile("sam"), "Sam").await?;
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
    let before = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    assert!(!before.carried.contains_key("SMN1"));

    let (_, summary) = e.seed(&mut c, "alex", &doc, &[]).await?;
    assert_eq!(summary.accepted, 1, "{summary:?}");
    assert_eq!(
        summary.reasons.get("structural_facts_read_late"),
        Some(&1),
        "{summary:?}"
    );
    assert!(!summary.reasons.contains_key("duplicate_facts_file"), "{summary:?}");
    let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    assert!(alex.carried.get("SMN1").is_some_and(|s| s.variants.contains(cn)));
    // Read once: the next import of the same bytes is a plain duplicate again.
    let (_, again) = e.seed(&mut c, "alex", &doc, &[]).await?;
    assert_eq!(again.reasons.get("duplicate_facts_file"), Some(&1), "{again:?}");
    Ok(())
}

/// Before any re-import, a structural finding that an older OwnHealth left unread never reads as "not
/// detected" on the couple screen, even where the file's coverage says the gene was assessed: that side
/// is "not assessed" with a hint to import the file again, and the view says so when no row names the
/// gene. Once the file is imported again, the finding counts.
#[tokio::test]
async fn an_unread_structural_finding_is_never_read_as_not_detected() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let cn = "ga4gh:CN.synthetic-smn1-exon7-del";
    let mut alex_doc = with(synthetic::alex_facts(), smn1_deletion(cn));
    for row in alex_doc["coverage"].as_array_mut().into_iter().flatten() {
        if row["id"] == "SMN1" {
            row["state"] = json!("assessed");
            if let Some(o) = row.as_object_mut() {
                o.shift_remove("reason");
            }
        }
    }
    let fid = alex_doc["structural_facts"][0]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    e.seed(&mut c, "alex", &alex_doc, &[]).await?;
    sqlx::query("delete from genome_finding where profile_id = $1 and fact_id = $2")
        .bind(e.profile("alex"))
        .bind(&fid)
        .execute(&mut *c)
        .await?;
    let open = Gate::new(true, false);

    // Sam has no genome yet: no row names SMN1, and the view still says Alex's file holds unread findings.
    let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    let sam = load_person(&mut c, &e.blobs, e.profile("sam"), "Sam").await?;
    let couple = join(&alex, &sam, &open, &open, "en")?;
    assert!(couple.rows.iter().all(|r| r["gene"] != "SMN1"), "{:?}", couple.rows);
    assert_eq!(couple.import_again.len(), 1, "{:?}", couple.import_again);
    assert!(couple.import_again[0].contains("Alex"));

    // Sam carries the deletion: Alex's side is not assessed, never not detected.
    e.seed(&mut c, "sam", &with(synthetic::sam_facts(), smn1_deletion(cn)), &[])
        .await?;
    let sam = load_person(&mut c, &e.blobs, e.profile("sam"), "Sam").await?;
    let couple = join(&alex, &sam, &open, &open, "en")?;
    let row = couple
        .rows
        .iter()
        .find(|r| r["gene"] == "SMN1")
        .cloned()
        .unwrap_or_default();
    assert_eq!(row["kind"], "ar_one_not_assessed", "{row}");
    assert_eq!(row["a"]["state"], "not_assessed", "{row}");
    assert_eq!(row["a"]["hint"], "import_again", "{row}");
    assert!(!row.to_string().contains("not_detected"), "{row}");

    // Imported again: the deletion is read, and both carry it.
    e.seed(&mut c, "alex", &alex_doc, &[]).await?;
    let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    let couple = join(&alex, &sam, &open, &open, "en")?;
    let row = couple
        .rows
        .iter()
        .find(|r| r["gene"] == "SMN1")
        .cloned()
        .unwrap_or_default();
    assert!(matches!(row["a"]["state"].as_str(), Some("carrier")), "{row}");
    assert!(couple.import_again.is_empty(), "{:?}", couple.import_again);
    Ok(())
}

/// A current dataset whose stored file the store lost may hold structural findings that were never read,
/// in any gene. That side is "not checked" with the hint to import the file again, never "not detected",
/// even where the file's coverage says the gene was assessed.
#[tokio::test]
async fn a_lost_facts_file_is_not_checked_never_a_negative() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let cn = "ga4gh:CN.synthetic-smn1-exon7-del";
    let mut alex_doc = synthetic::alex_facts();
    for row in alex_doc["coverage"].as_array_mut().into_iter().flatten() {
        if row["id"] == "SMN1" {
            row["state"] = json!("assessed");
            if let Some(o) = row.as_object_mut() {
                o.shift_remove("reason");
            }
        }
    }
    e.seed(&mut c, "alex", &alex_doc, &[]).await?;
    e.seed(&mut c, "sam", &with(synthetic::sam_facts(), smn1_deletion(cn)), &[])
        .await?;
    let open = Gate::new(true, false);
    let smn1 = |rows: &[Value]| rows.iter().find(|r| r["gene"] == "SMN1").cloned().unwrap_or_default();
    let sam = load_person(&mut c, &e.blobs, e.profile("sam"), "Sam").await?;

    // Positive control: with its file in the store, Alex's whole genome reads SMN1 as not detected.
    let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    let row = smn1(&join(&alex, &sam, &open, &open, "en")?.rows);
    assert_eq!(row["a"]["state"], "not_detected", "{row}");

    // The store loses Alex's facts file.
    let sha: String = sqlx::query_scalar(
        "select encode(facts_blob, 'hex') from genome_dataset where profile_id = $1 and status = 'current'",
    )
    .bind(e.profile("alex"))
    .fetch_one(&mut *c)
    .await?;
    assert!(e.blobs.delete(BlobOwner::Profile(e.profile("alex")), &sha)?);
    let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    let couple = join(&alex, &sam, &open, &open, "en")?;
    let row = smn1(&couple.rows);
    assert_eq!(row["a"]["state"], "not_assessed", "{row}");
    assert_eq!(row["a"]["label"], text("side.unreadable", "en", &[]), "{row}");
    assert_eq!(row["a"]["hint"], "import_again", "{row}");
    assert_eq!(row["kind"], "ar_one_not_assessed", "{row}");
    assert!(!row.to_string().contains("not_detected"), "{row}");
    assert_eq!(couple.import_again.len(), 1, "{:?}", couple.import_again);
    assert!(couple.import_again[0].contains("Alex"), "{:?}", couple.import_again);
    Ok(())
}
