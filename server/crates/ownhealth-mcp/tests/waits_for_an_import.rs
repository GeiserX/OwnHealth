//! Measurement for issue 607, scratch only: what an agent's proposal, its document list and a person's
//! approval do while a file of the same profile is imported. All data is made up.

mod common;

use std::time::Instant;

use common::*;
use ownhealth_core::access::Principal;
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_mcp::tools::change;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, Postgres, Transaction};
use uuid::Uuid;

/// A one-result FHIR file of Alex's, read in a transaction that stays open, and its backend.
async fn open_import(w: &World) -> anyhow::Result<(Transaction<'static, Postgres>, i32)> {
    let file = json!({"resourceType": "Bundle", "id": "synthetic-607", "type": "collection", "entry": [
        {"resource": {"resourceType": "Patient", "id": "alex", "name": [{"family": "Rivera", "given": ["Alex"]}]}},
        {"resource": {
            "resourceType": "Observation", "id": "synthetic-607-1", "status": "final",
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
                                      "code": "laboratory"}]}],
            "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
            "subject": {"reference": "Patient/alex"},
            "effectiveDateTime": "2026-05-12T09:00:00+01:00",
            "valueQuantity": {"value": 95.0, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
        }},
    ]});
    let (alex, household) = (w.pid("alex"), w.family.household_id);
    let bytes = serde_json::to_vec(&file)?;
    let sha = w.rt.blobs.put_bytes(BlobOwner::Profile(alex), &bytes)?;
    let mut tx = w.db.pool.begin().await?;
    ownhealth_core::family::shared::lock_history(&mut tx, household).await?;
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("synthetic-607.json"),
            ..NewDocument::upload(household, Some(alex), &sha, "application/fhir+json", bytes.len() as i64)
        },
    )
    .await?;
    tx.commit().await?;
    let mut import = w.db.pool.begin().await?;
    let summary = ownhealth_ingest_structured::fhir::import_fhir(&mut import, &w.rt.blobs, doc.id).await?;
    println!("import: accepted {}, queued {}", summary.accepted, summary.queued);
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *import)
        .await?;
    Ok((import, holder))
}

fn procedure(request: Uuid) -> Value {
    json!({"profile": "alex", "request_id": request, "record_kind": "procedure", "op": "add",
           "fields": {"text": "Synthetic procedure"}})
}

fn calls(request: Uuid) -> [(&'static str, Value); 3] {
    [
        ("propose_change", procedure(request)),
        (
            "propose",
            json!({"profile": "alex", "kind": "note", "payload": {"text": "Nota de prueba."}, "request_id": request}),
        ),
        ("list_documents", json!({"profile": "alex"})),
    ]
}

async fn proposals(w: &World) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("select count(*) from review_item where proposed_by_token is not null")
            .fetch_one(&w.db.pool)
            .await?,
    )
}

/// Approve `item` in a transaction of its own, as the review page does.
async fn approve(w: &World, item: Uuid) -> Result<usize, String> {
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let mut tx = w.db.pool.begin().await.map_err(|e| e.to_string())?;
    let done = change::accept_queued(&mut tx, &w.rt, &reviewer, item, None)
        .await
        .map_err(|e| format!("{e:?}"))?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(done.len())
}

async fn queued(c: &Client) -> anyhow::Result<Uuid> {
    let sent = c.call_tool("propose_change", procedure(Uuid::new_v4())).await?.ok();
    Ok(sent["data"]["proposal_id"].as_str().unwrap_or_default().parse()?)
}

/// Today: each path waits until the import ends, however long that takes.
#[tokio::test]
async fn today_each_path_waits_for_the_whole_import() -> R {
    ownhealth_ingest_structured::register();
    for at in 0..4 {
        let w = world().await?;
        let c = w.connect_real(&w.tok().await?).await?;
        let item = queued(&c).await?;
        let (import, holder) = open_import(&w).await?;
        let started = Instant::now();
        let release = async {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            import.commit().await
        };
        if at < 3 {
            let (tool, args) = calls(Uuid::new_v4())[at].clone();
            let call = c.call_tool(tool, args);
            tokio::pin!(call);
            until_it_waits(&w, holder, call.as_mut(), tool).await?;
            let (released, answer) = tokio::join!(release, call);
            released?;
            let answer = answer?;
            println!("no limit, {tool}: {:?}, error {}", started.elapsed(), answer.is_error);
            assert!(!answer.is_error, "{tool}: {}", answer.raw);
        } else {
            let call = approve(&w, item);
            tokio::pin!(call);
            until_it_waits(&w, holder, call.as_mut(), "an approval").await?;
            let (released, answer) = tokio::join!(release, call);
            released?;
            println!("no limit, approval: {:?}, {answer:?}", started.elapsed());
            assert_eq!(answer, Ok(1));
        }
        assert!(started.elapsed().as_secs() >= 3, "it did not wait for the import");
    }
    Ok(())
}

/// With a limit of 500 ms on every lock wait: what each path answers, what it saves, and whether the same
/// request works after the import.
#[tokio::test]
async fn with_a_short_limit_nothing_is_saved_and_the_same_request_works_later() -> R {
    ownhealth_ingest_structured::register();
    let w = world().await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let item = queued(&c).await?;
    // the limit counts for new connections, so the pool gets new ones
    let mut admin = PgConnection::connect(&w.db.url).await?;
    let limit = format!("alter database \"{}\" set lock_timeout = '500ms'", w.db.name);
    sqlx::query(sqlx::AssertSqlSafe(limit)).execute(&mut admin).await?;
    sqlx::query(
        "select pg_terminate_backend(pid) from pg_stat_activity \
         where datname = current_database() and pid <> pg_backend_pid()",
    )
    .execute(&mut admin)
    .await?;
    let (import, _) = open_import(&w).await?;
    let before = proposals(&w).await?;
    let requests = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    for (at, request) in requests.iter().enumerate() {
        let (tool, args) = calls(*request)[at].clone();
        let started = Instant::now();
        let answer = c.call_tool(tool, args).await?;
        println!("500 ms, {tool}: {:?}, code {}", started.elapsed(), answer.sc["code"]);
        println!("  {}", answer.raw);
        assert!(answer.is_error, "{tool}: {}", answer.raw);
    }
    let started = Instant::now();
    let refused = approve(&w, item).await;
    println!("500 ms, approval: {:?}, {refused:?}", started.elapsed());
    assert!(refused.is_err());
    assert_eq!(proposals(&w).await?, before, "a refused proposal was saved");
    let status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(item)
        .fetch_one(&w.db.pool)
        .await?;
    println!("the proposal after the refused approval: {status}");

    import.commit().await?;
    for (at, request) in requests.iter().enumerate() {
        let (tool, args) = calls(*request)[at].clone();
        let answer = c.call_tool(tool, args).await?;
        println!("after the import, {tool}: error {}", answer.is_error);
        assert!(!answer.is_error, "{tool}: {}", answer.raw);
    }
    assert_eq!(approve(&w, item).await, Ok(1));
    assert_eq!(proposals(&w).await?, before + 2);
    Ok(())
}
