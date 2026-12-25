//! A genome finding the person withdrew leaves an agent's answers, including what an agent could reach
//! from before: a stored ClinVar event that rests on it, and its source handle. All data is synthetic.

mod common;

use common::*;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};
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
        add_obs(c, alex, o, None).await?;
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

/// The state hash of a status answer, and whether one of its flags, on any page, cites `src`.
async fn status_as_of(w: &World, at: &str, src: &str) -> anyhow::Result<(Value, bool)> {
    let c = w.connect_real(&w.tok().await?).await?;
    let mut args = json!({"profile": "alex", "as_of": at});
    let (mut hash, mut cited) = (Value::Null, false);
    for _ in 0..20 {
        let page = c.call_tool("get_health_status", args.clone()).await?.ok();
        assert!(page["data"]["state_hash"].is_string(), "{page}");
        hash = page["data"]["state_hash"].clone();
        cited |= page["data"]["flags"].to_string().contains(src);
        let Some(next) = page["next_cursor"].as_str() else {
            return Ok((hash, cited));
        };
        args["cursor"] = json!(next);
    }
    anyhow::bail!("the status has more than 20 pages, {hash}, {cited}")
}

/// The status reads whole days, and the source rule judges a withdrawal at the end of the same day. The flags an agent
/// sees and the hash then tell of the same genome: for a result restored that day both hold it, and for one that
/// stays withdrawn both are those of a person without it (#628).
#[tokio::test]
async fn the_status_flags_and_the_state_hash_tell_of_the_same_genome() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    // Alex takes atorvastatin, so this result gives a flag
    let id = fact_id("pgx", "SLCO1B1", "SLCO1B1");
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("HM-STATUS");
    doc["facts"] = json!([{
        "id": id,
        "category": "pgx",
        "gene": "SLCO1B1",
        "value": {"diplotype": "*1/*5", "phenotype": "Decreased Function", "call_state": "alt"},
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    }]);
    let (blobs, home) = (&w.rt.blobs, w.family.household_id);
    let imported = Some("2026-06-01T08:00:00Z".parse()?);
    synthetic::seed_genome(&mut c, blobs, home, alex, &doc, &[], "genome-facts.json", imported).await?;
    let src: String = sqlx::query_scalar("select src_id from genome_finding where profile_id = $1 and fact_id = $2")
        .bind(alex)
        .bind(&id)
        .fetch_one(&mut *c)
        .await?;
    sqlx::query(
        "insert into genome_finding_withdrawal (profile_id, fact_id, reason, withdrawn_at, restored_at) values \
         ($1, $2, 'Synthetic', '2026-06-10T10:00:00Z', '2026-06-10T14:00:00Z'), \
         ($1, $2, 'Synthetic', '2026-06-12T10:00:00Z', null)",
    )
    .bind(alex)
    .bind(&id)
    .execute(&mut *c)
    .await?;

    let day = status_as_of(&w, "2026-06-10", &src).await?;
    assert!(day.1, "the flag is there at the end of the day");
    let noon = status_as_of(&w, "2026-06-10T12:00:00Z", &src).await?;
    assert_eq!(noon, day, "the hash and the flag of one moment");

    let gone = status_as_of(&w, "2026-06-12T12:00:00Z", &src).await?;
    assert!(!gone.1, "no flag cites a withdrawn result");
    // the same person without the result
    sqlx::query("delete from genome_finding where profile_id = $1 and fact_id = $2")
        .bind(alex)
        .bind(&id)
        .execute(&mut *c)
        .await?;
    let never = status_as_of(&w, "2026-06-12T12:00:00Z", &src).await?;
    assert_eq!(gone, never, "the hash of a person without the result");
    let never = status_as_of(&w, "2026-06-10T12:00:00Z", &src).await?;
    assert_ne!(never.0, day.0, "the result is part of the hash");
    Ok(())
}
