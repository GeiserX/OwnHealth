//! A converted phenotype in `check_drug` rests on the genome result and on the medicine that converts it. The
//! entry names the medicine in `src` and both in `based_on`. When the result's source is hidden, the entry and
//! the guidance that rests on it go too (issue 568). All data is made up.

mod common;

use common::*;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};

#[tokio::test]
async fn a_converted_phenotype_is_left_out_when_the_source_of_its_result_is_hidden() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("HR-01");
    doc["facts"] = json!([{
        "id": fact_id("pgx", "CYP2D6", "CYP2D6"),
        "category": "pgx",
        "gene": "CYP2D6",
        "value": {"diplotype": "*1/*1", "phenotype": "Normal Metabolizer", "activity_score": 2.0, "call_state": "alt"},
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    }]);
    let name = "genome-facts.json";
    synthetic::seed_genome(
        &mut conn,
        &w.rt.blobs,
        w.family.household_id,
        pid,
        &doc,
        &[],
        name,
        None,
    )
    .await?;
    let medicine = json!({"profile_id": pid, "name": "Paroxetine", "ingredient": "paroxetine",
                          "strength": "20 mg", "started": "2026-04-01"});
    let medicine_src = add_record_json(&mut conn, "medication", medicine, pid).await?;
    drop(conn);
    let result_src: String =
        sqlx::query_scalar("select src_id from genome_finding where profile_id = $1 and gene = 'CYP2D6'")
            .bind(pid)
            .fetch_one(&w.db.pool)
            .await?;

    let token = w.tok().await?;
    let handle = w.handle(&token, "alex").await?;
    let c = w.connect_real(&token).await?;
    let quotes_it = |env: &Value| {
        env["data"]["guidance"]
            .as_array()
            .is_some_and(|g| g.iter().any(|g| g["based_on"].to_string().contains(&result_src)))
    };
    for hidden in [false, true] {
        if hidden {
            let done = sqlx::query("update src set document_detached = true where id = $1")
                .bind(&result_src)
                .execute(&w.db.pool)
                .await?;
            assert_eq!(done.rows_affected(), 1);
        }
        for profile in ["alex", handle.as_str()] {
            let r = c
                .call_tool("check_drug", json!({"profile": profile, "drug": "codeine"}))
                .await?;
            assert!(!r.is_error, "{}", r.raw);
            let converted = &r.sc["data"]["phenoconversion"];
            if hidden {
                assert_eq!(converted, &json!([]), "{profile}: {}", r.sc);
                assert!(!dumps(&r.raw).contains(&result_src), "{profile}: {}", r.sc);
            } else {
                assert_eq!(converted[0]["src"], json!(medicine_src), "{profile}: {}", r.sc);
                assert_eq!(
                    converted[0]["based_on"],
                    json!([result_src, medicine_src]),
                    "{profile}: {}",
                    r.sc
                );
                assert!(quotes_it(&r.sc), "{profile}: {}", r.sc);
            }
        }
    }
    Ok(())
}
