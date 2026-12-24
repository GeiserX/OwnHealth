//! Scratch only. A made-up child carries, in a calls VCF, every variant that changed between two public ClinVar
//! releases. No finding names any of them. Which changes and alerts does the comparison store?
mod common;
use common::{R, env};
use ownhealth_genome::clinvar;
use ownhealth_genome::synthetic::{self, VcfRow, write_vcf};
use serde_json::Value;
use std::fmt::Write as _;

#[tokio::test(flavor = "multi_thread")]
async fn counts() -> R {
    let Ok(dir) = std::env::var("PROBE_DIR") else {
        return Ok(());
    };
    let rows: Vec<VcfRow> = std::fs::read_to_string(format!("{dir}/calls.tsv"))?
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            Some(VcfRow::new(f[0], f[1].parse().ok()?, f[2], f[3], "0/1"))
        })
        .collect();
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::lucia_facts();
    if let Some(facts) = doc["facts"].as_array_mut() {
        facts.retain(|f| f["gene"] == "TPMT");
    }
    let files = vec![("calls_vcf".to_string(), write_vcf("LR-01.vcf.gz", &rows, "LR-01")?)];
    let owner = ownhealth_core::blobs::BlobOwner::Reference;
    let (doc, attached) = synthetic::with_files(&doc, &e.blobs, owner, &files)?;
    e.seed(&mut c, "lucia", &doc, &attached).await?;
    for f in ["x.vcf.gz", "y.vcf.gz"] {
        let done = clinvar::diff_release(&e.db.pool, &e.blobs, std::path::Path::new(&format!("{dir}/{f}"))).await?;
        println!("{f}: {done:?}");
    }
    let told: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('vid', variation_id, 'kind', kind, 'alerted', alerted, 'sensitive', sensitive, \
         'adult_onset', adult_onset, 'carrier', carrier, 'to', release_to, 'old', old, 'new', new, 'fact', fact_id, 'by_record', r.by_record, 'reader', r.minor) \
         from genome_event e join genome_event_reader r on r.event_id = e.id where profile_id = $1",
    )
    .bind(e.profile("lucia"))
    .fetch_all(&mut *c)
    .await?;
    let mut out = String::new();
    for t in &told {
        writeln!(out, "{t}")?;
    }
    std::fs::write(format!("{dir}/events.ndjson"), out)?;
    println!("{} calls, {} changes", rows.len(), told.len());
    Ok(())
}
