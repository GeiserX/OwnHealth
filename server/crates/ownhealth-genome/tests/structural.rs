//! A structural-variant carrier finding (rule 10), sent in `structural_facts`, imports, keeps its copy-number key, and reaches the
//! couple carrier screen like any other carrier finding. Made-up positions and ids.

mod common;

use std::sync::Arc;

use common::{R, count, env};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::jobs::{EnqueueOptions, JobContext, enqueue, run_one};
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

/// The database is upgraded after the worker took the job that reads those findings late (#520). They are not stored,
/// and the job goes back to the queue with the attempt it had. A worker of the current version stores them.
#[tokio::test]
async fn structural_findings_are_not_read_late_on_a_newer_schema() -> R {
    let e = env().await?;
    ownhealth_genome::register();
    let alex = e.profile("alex");
    let doc = with(
        synthetic::alex_facts(),
        smn1_deletion("ga4gh:CN.synthetic-smn1-exon7-del"),
    );
    let fid = doc["structural_facts"][0]["id"].as_str().unwrap_or_default();
    let mut c = e.conn().await?;
    let (document, _) = e.seed(&mut c, "alex", &doc, &[]).await?;
    let gone = sqlx::query("delete from genome_finding where profile_id = $1 and fact_id = $2")
        .bind(alex)
        .bind(fid)
        .execute(&mut *c)
        .await?;
    assert_eq!(gone.rows_affected(), 1);
    let read = count(&mut c, "genome_finding", alex).await?;
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(document)
        .fetch_one(&mut *c)
        .await?;
    let payload = json!({"blob_sha256": sha, "filename": "genome-facts.json",
                         "household_id": e.fam.household_id, "profile_id": alex});
    let job = enqueue(&mut c, "import.genome_facts", &payload, EnqueueOptions::default())
        .await?
        .ok_or_else(|| anyhow::anyhow!("not queued"))?;
    // no worker takes a job on a newer schema, so the upgrade lands in the moment this one is taken
    sqlx::raw_sql(
        "create function synthetic_upgrade() returns trigger language plpgsql as $$ begin \
         insert into schema_migrations (version, name, checksum) values (9999, 'future', 'synthetic'); \
         return null; end $$; \
         create trigger synthetic_upgrade after update of state on job for each row \
         when (new.state = 'running') execute function synthetic_upgrade()",
    )
    .execute(&mut *c)
    .await?;
    let settings = e.db.settings(e.dir.path())?;
    let ctx = JobContext::new(e.db.pool.clone(), Arc::new(settings), e.blobs.clone());
    let kinds = ["import.genome_facts".to_string()];
    let ran = run_one(&ctx, "core", Some(&kinds)).await?;
    assert_eq!(ran.map(|j| j.id), Some(job));
    assert_eq!(
        count(&mut c, "genome_finding", alex).await?,
        read,
        "a finding was stored on a newer schema"
    );
    let (state, attempts, error): (String, i32, Option<String>) =
        sqlx::query_as("select state, attempts, last_error from job where id = $1")
            .bind(job)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!((state.as_str(), attempts), ("queued", 0), "{error:?}");
    assert!(
        error.as_deref().is_some_and(|e| e.starts_with("SchemaNewerError")),
        "{error:?}"
    );

    // control: the same job reads them late on the schema this process knows
    sqlx::raw_sql("drop trigger synthetic_upgrade on job; delete from schema_migrations where version = 9999")
        .execute(&mut *c)
        .await?;
    let ran = run_one(&ctx, "core", Some(&kinds)).await?;
    assert_eq!(ran.map(|j| j.id), Some(job));
    let (state, result): (String, Option<Value>) = sqlx::query_as("select state, result from job where id = $1")
        .bind(job)
        .fetch_one(&mut *c)
        .await?;
    let result = result.unwrap_or_default();
    assert_eq!(state, "done", "{result}");
    assert_eq!(result["reasons"]["structural_facts_read_late"], 1, "{result}");
    assert_eq!(count(&mut c, "genome_finding", alex).await?, read + 1);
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

/// While sensitive results are off, an unread structural finding tagged `adult_onset` withholds its gene, as
/// one tagged `sensitive` does: the importer counts both as sensitive. The stored file is swapped in, as
/// an OwnHealth that did not know `structural_facts` stored it without a look at them.
#[tokio::test]
async fn an_unread_adult_onset_structural_finding_withholds_its_gene() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let cn = "ga4gh:CN.synthetic-smn1-exon7-del";
    e.seed(&mut c, "alex", &synthetic::alex_facts(), &[]).await?;
    e.seed(&mut c, "sam", &with(synthetic::sam_facts(), smn1_deletion(cn)), &[])
        .await?;
    let sam = load_person(&mut c, &e.blobs, e.profile("sam"), "Sam").await?;
    let off = Gate::new(false, false);
    let mut answers = Vec::new();
    for level in ["normal", "sensitive", "adult_onset"] {
        let mut finding = smn1_deletion(cn);
        finding["sensitivity"]["level"] = json!(level);
        let file = with(synthetic::alex_facts(), finding).to_string();
        let sha = e
            .blobs
            .put_bytes(BlobOwner::Profile(e.profile("alex")), file.as_bytes())?;
        let updated = sqlx::query(
            "update genome_dataset set facts_blob = decode($1, 'hex') where profile_id = $2 and status = 'current'",
        )
        .bind(&sha)
        .bind(e.profile("alex"))
        .execute(&mut *c)
        .await?;
        assert_eq!(updated.rows_affected(), 1);
        let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
        assert!(alex.unread.contains_key("SMN1"), "{level}: {:?}", alex.unread);
        let couple = join(&alex, &sam, &off, &off, "en")?;
        let named = json!([couple.rows, couple.import_again]).to_string().contains("SMN1");
        answers.push((level, named, couple.withheld));
    }
    let withheld = answers[0].2;
    assert_eq!(
        answers,
        [
            ("normal", true, withheld),
            ("sensitive", false, withheld + 1),
            ("adult_onset", false, withheld + 1),
        ],
        "(level, gene named, rows withheld)"
    );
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

/// A current dataset whose stored file is present in the store but no longer parses as JSON may hold
/// structural findings that were never read, in any gene. That side is "not checked" with the hint to
/// import the file again, never "not detected", and no 1 in 4 figure rests on it.
#[tokio::test]
async fn a_corrupt_facts_file_is_not_checked_never_a_negative() -> R {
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
    let cftr_fact = common::fact_mut(&mut alex_doc, "CFTR").clone();
    let mut sam_doc = with(synthetic::sam_facts(), smn1_deletion(cn));
    sam_doc["assay"] = json!({"type": "wgs", "build": "GRCh38", "platform": "Illumina 30x (synthetic)"});
    if let Some(facts) = sam_doc["facts"].as_array_mut() {
        facts.push(cftr_fact);
    }
    e.seed(&mut c, "alex", &alex_doc, &[]).await?;
    e.seed(&mut c, "sam", &sam_doc, &[]).await?;
    let open = Gate::new(true, false);
    let by_gene = |rows: &[Value], gene: &str| rows.iter().find(|r| r["gene"] == gene).cloned().unwrap_or_default();
    let sam = load_person(&mut c, &e.blobs, e.profile("sam"), "Sam").await?;

    // Positive control: with a valid stored file, Alex's whole genome reads SMN1 as not detected and
    // CFTR gives the 1 in 4 figure.
    let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    let before = join(&alex, &sam, &open, &open, "en")?;
    let smn1 = by_gene(&before.rows, "SMN1");
    assert_eq!(smn1["a"]["state"], "not_detected", "{smn1}");
    let cftr = by_gene(&before.rows, "CFTR");
    assert_eq!(cftr["kind"], "ar_both", "{cftr}");
    assert_eq!(cftr["risk"], "1/4", "{cftr}");

    // Store non-JSON bytes in the blob store and point Alex's dataset at them: the file is present,
    // so unread_structural reaches the JSON parse failure branch.
    let corrupt_sha = e
        .blobs
        .put_bytes(BlobOwner::Profile(e.profile("alex")), b"{not valid json")?;
    let updated = sqlx::query(
        "update genome_dataset set facts_blob = decode($1, 'hex') where profile_id = $2 and status = 'current'",
    )
    .bind(&corrupt_sha)
    .bind(e.profile("alex"))
    .execute(&mut *c)
    .await?;
    assert_eq!(updated.rows_affected(), 1);

    let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    let couple = join(&alex, &sam, &open, &open, "en")?;
    let smn1 = by_gene(&couple.rows, "SMN1");
    assert_eq!(smn1["a"]["state"], "not_assessed", "{smn1}");
    assert_eq!(smn1["a"]["label"], text("side.unreadable", "en", &[]), "{smn1}");
    assert_eq!(smn1["a"]["hint"], "import_again", "{smn1}");
    assert_eq!(smn1["kind"], "ar_one_not_assessed", "{smn1}");
    for r in &couple.rows {
        assert_ne!(r["a"]["state"], "not_detected", "{r}");
        assert!(!r.to_string().contains("not_detected"), "{r}");
    }
    let cftr = by_gene(&couple.rows, "CFTR");
    assert_eq!(cftr["kind"], "ar_both_no_figure", "{cftr}");
    assert_eq!(cftr["risk"], Value::Null, "{cftr}");
    assert_eq!(couple.import_again.len(), 1, "{:?}", couple.import_again);
    assert!(couple.import_again[0].contains("Alex"), "{:?}", couple.import_again);
    Ok(())
}
