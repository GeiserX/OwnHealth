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

/// The genes of a get_genome_findings answer.
fn genes(page: &serde_json::Value) -> Vec<String> {
    page["data"]["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["gene"].as_str().map(str::to_string))
        .collect()
}

/// A read as of an instant before the withdrawal answers for that instant: it still cites the finding,
/// as the app's own history does. A read for now leaves it out.
#[tokio::test]
async fn a_read_as_of_before_the_withdrawal_still_cites_the_finding() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let fact_id: String = sqlx::query_scalar("select fact_id from genome_finding where src_id = $1")
        .bind(w.s("slco1b1"))
        .fetch_one(&mut *c)
        .await?;
    let before: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *c).await?;
    ownhealth_genome::withdrawal::withdraw(&mut c, alex, &fact_id, "a lab artefact", None).await?;
    let cl = w.connect(&w.tok().await?).await?;
    let now = cl
        .call_tool("get_genome_findings", json!({"profile": "alex"}))
        .await?
        .ok();
    assert!(!genes(&now).contains(&"SLCO1B1".to_string()), "{now}");
    let as_of = before.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let then = cl
        .call_tool("get_genome_findings", json!({"profile": "alex", "as_of": as_of}))
        .await?
        .ok();
    assert!(genes(&then).contains(&"SLCO1B1".to_string()), "{then}");
    Ok(())
}

/// Enough observations of Alex that a search for "Analito" answers in more than one page.
async fn many_results(c: &mut sqlx::PgConnection, alex: Uuid) -> R {
    for i in 0..300 {
        let o = obs(
            &format!("Analito {i} de prueba"),
            "50",
            Some("mg/dL"),
            &format!("analyte_{i:03}"),
            None,
            &format!("2026-03-1{}", i % 9),
        );
        add_obs(&mut *c, alex, o, None).await?;
    }
    Ok(())
}

/// A cursor taken before a withdrawal (or a restore) of the profile is refused: its pages read the
/// store as of the first page, which would still show the finding. The agent starts over.
#[tokio::test]
async fn a_cursor_from_before_a_withdrawal_is_refused() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    many_results(&mut c, alex).await?;
    let fact_id: String = sqlx::query_scalar("select fact_id from genome_finding where src_id = $1")
        .bind(w.s("slco1b1"))
        .fetch_one(&mut *c)
        .await?;
    let cl = w.connect(&w.tok().await?).await?;
    let args = json!({"profile": "alex", "query": "Analito"});
    let first = cl.call_tool("search_observations", args.clone()).await?.ok();
    let cursor = first["next_cursor"].as_str().map(str::to_string);
    assert!(cursor.is_some(), "{first}");
    let mut next = args.clone();
    next["cursor"] = json!(cursor);
    // Unchanged, the cursor works.
    cl.call_tool("search_observations", next.clone()).await?.ok();
    ownhealth_genome::withdrawal::withdraw(&mut c, alex, &fact_id, "a lab artefact", None).await?;
    let e = cl.call_tool("search_observations", next).await?.err();
    assert_eq!(e["code"], "bad_input", "{e}");
    // A fresh call works.
    cl.call_tool("search_observations", args).await?.ok();
    Ok(())
}

/// A withdrawal whose transaction began before the first page and commits after it is a change after
/// the first page: its cursor is refused, though the withdrawal's transaction started before the page.
#[tokio::test]
async fn a_withdrawal_in_flight_at_the_first_page_refuses_its_cursor() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    many_results(&mut c, alex).await?;
    let fact_id: String = sqlx::query_scalar("select fact_id from genome_finding where src_id = $1")
        .bind(w.s("slco1b1"))
        .fetch_one(&mut *c)
        .await?;
    let cl = w.connect(&w.tok().await?).await?;
    let args = json!({"profile": "alex", "query": "Analito"});
    let mut tx = w.db.pool.begin().await?;
    ownhealth_genome::withdrawal::withdraw(&mut tx, alex, &fact_id, "a lab artefact", None).await?;
    let first = cl.call_tool("search_observations", args.clone()).await?.ok();
    let cursor = first["next_cursor"].as_str().map(str::to_string);
    assert!(cursor.is_some(), "{first}");
    tx.commit().await?;
    let mut next = args;
    next["cursor"] = json!(cursor);
    let e = cl.call_tool("search_observations", next).await?.err();
    assert_eq!(e["code"], "bad_input", "{e}");
    Ok(())
}
