//! A genome finding the person withdrew leaves an agent's answers, including what an agent could reach
//! from before: a stored ClinVar event that rests on it, and its source handle. All data is synthetic.

mod common;

use common::*;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn a_withdrawn_finding_leaves_comparison_events_and_its_source() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let src = w.s("slco1b1");
    {
        let mut c = w.conn().await?;
        let (fact_id, dataset_id): (String, Uuid) =
            sqlx::query_as("select fact_id, dataset_id from genome_finding where src_id = $1")
                .bind(&src)
                .fetch_one(&mut *c)
                .await?;
        // A made-up ClinVar change at the finding's site, stored before the withdrawal.
        sqlx::query(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted) values ($1, $2, 999001, 'significance_changed', \
             'SLCO1B1', false, false, false, jsonb_build_object('class', 'vus', 'stars', 1, 'fact_id', $3::text), \
             '{\"class\": \"plp\", \"significance\": \"Pathogenic\", \"stars\": 2}', '2026-10-05', '2026-10-12', false)",
        )
        .bind(alex)
        .bind(dataset_id)
        .bind(&fact_id)
        .execute(&mut *c)
        .await?;
        let c2 = w.connect_real(&w.tok().await?).await?;
        let events = c2
            .call_tool("list_genome_comparisons", json!({"profile": "alex", "view": "events"}))
            .await?
            .ok();
        assert_eq!(events["data"]["items"].as_array().map_or(0, Vec::len), 1, "{events}");
        c2.call_tool("get_source", json!({"src_id": &src})).await?.ok();

        ownhealth_genome::withdrawal::withdraw(&mut c, alex, &fact_id, "a lab artefact", None).await?;
    }
    let c = w.connect_real(&w.tok().await?).await?;
    let events = c
        .call_tool("list_genome_comparisons", json!({"profile": "alex", "view": "events"}))
        .await?
        .ok();
    assert_eq!(events["data"]["items"], json!([]), "{events}");
    let e = c.call_tool("get_source", json!({"src_id": &src})).await?.err();
    assert_eq!(e["code"], "unknown", "{e}");
    Ok(())
}
