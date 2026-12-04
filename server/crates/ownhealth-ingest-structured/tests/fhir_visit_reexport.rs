//! A visit whose end was corrected in review stays corrected when the same issuer sends the
//! same Encounter again (#239). Synthetic data only.

mod common;

use common::{Env, JSON, R, family, fhir_file, store_doc};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::records::list_records;
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_ingest_structured::fhir::import_fhir;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

const ISSUER: &str = "urn:synthetic-issuer-x";
const BAD_END: &str = "2026-05-11T09:00:00+02:00";

fn encounter(end: &str) -> anyhow::Result<Value> {
    let bundle: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let entries = bundle["entry"].as_array().expect("fixture entries");
    let mut enc = entries
        .iter()
        .find(|e| e["resource"]["resourceType"] == "Encounter")
        .expect("synthetic encounter")["resource"]
        .clone();
    enc["period"]["end"] = json!(end);
    Ok(enc)
}

fn bundle(issuer: &str, export: &str, enc: Value) -> anyhow::Result<Vec<u8>> {
    let source: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let mut patient = source["entry"]
        .as_array()
        .expect("fixture entries")
        .iter()
        .find(|e| e["resource"]["resourceType"] == "Patient")
        .expect("synthetic patient")["resource"]
        .clone();
    patient["identifier"] = json!([{"system": issuer, "value": "synthetic-alex"}]);
    Ok(serde_json::to_vec(&json!({
        "resourceType": "Bundle", "id": export, "type": "collection",
        "entry": [{"resource": patient}, {"resource": enc}],
    }))?)
}

async fn import(
    conn: &mut PgConnection,
    env: &Env,
    fam: &ownhealth_core::demo::Family,
    issuer: &str,
    export: &str,
    enc: Value,
) -> anyhow::Result<(Uuid, ImportSummary)> {
    let doc = store_doc(
        conn,
        &env.blobs,
        fam,
        "alex",
        &bundle(issuer, export, enc)?,
        "visit.json",
        JSON,
    )
    .await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

async fn held_visits(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<ReviewItem>> {
    Ok(review::list_items(
        conn,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?
    .into_iter()
    .filter(|i| i.payload["record_kind"] == "visit")
    .collect())
}

#[tokio::test]
async fn a_corrected_visit_end_survives_an_unchanged_reexport() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");

    // the visit ends before it starts: held without its end, then corrected in review
    let (d1, _) = import(&mut tx, &env, &fam, ISSUER, "export-1", encounter(BAD_END)?).await?;
    let held = held_visits(&mut tx, d1).await?;
    assert_eq!(held.len(), 1);
    let edits = json!({"period_end": "2026-05-12T09:15:00+02:00"});
    review::accept(&mut tx, held[0].id, fam.user("alex"), Some(&edits)).await?;
    let corrected = json!("2026-05-12T07:15:00+00:00");

    // the same issuer sends the identical Encounter again: a duplicate, nothing to review
    let (d2, again) = import(&mut tx, &env, &fam, ISSUER, "export-2", encounter(BAD_END)?).await?;
    assert_eq!(again.reasons.get("duplicate"), Some(&1), "{again:?}");
    assert!(!again.reasons.contains_key("conflict"), "{again:?}");
    assert!(held_visits(&mut tx, d2).await?.is_empty());
    let visits = list_records(&mut tx, "visit", p, None, true).await?;
    assert_eq!(visits.len(), 1);
    assert_eq!(visits[0]["period_end"], corrected);

    // control: a changed end is a new upstream version and waits as a conflict
    let (d3, changed) = import(
        &mut tx,
        &env,
        &fam,
        ISSUER,
        "export-3",
        encounter("2026-05-12T10:00:00+02:00")?,
    )
    .await?;
    assert!(!changed.reasons.contains_key("duplicate"), "{changed:?}");
    let held = held_visits(&mut tx, d3).await?;
    assert_eq!(held.len(), 1);
    assert!(
        held[0].payload["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .any(|c| c["name"] == "upstream_version" && c["reason"] == "conflict"),
        "{:?}",
        held[0].payload
    );
    assert_eq!(held[0].payload["supersedes"], json!(visits[0]["id"]));
    Ok(())
}

#[tokio::test]
async fn a_visit_accepted_without_edits_is_skipped_on_reexport() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (doc, _) = import(&mut tx, &env, &fam, ISSUER, "original", encounter(BAD_END)?).await?;
    let held = held_visits(&mut tx, doc).await?;
    assert_eq!(held.len(), 1);
    review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;

    for (export, end) in [
        ("unchanged", BAD_END),
        ("different-bad-end", "2026-05-10T09:00:00+02:00"),
    ] {
        let (doc, summary) = import(&mut tx, &env, &fam, ISSUER, export, encounter(end)?).await?;
        assert_eq!(summary.reasons.get("duplicate"), Some(&1), "{summary:?}");
        assert!(held_visits(&mut tx, doc).await?.is_empty());
    }
    let visits = list_records(&mut tx, "visit", fam.profile("alex"), None, true).await?;
    assert_eq!(visits.len(), 1);
    assert!(visits[0]["period_end"].is_null());
    Ok(())
}

#[tokio::test]
async fn the_same_visit_from_another_issuer_is_skipped() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (doc, _) = import(&mut tx, &env, &fam, ISSUER, "original", encounter(BAD_END)?).await?;
    let held = held_visits(&mut tx, doc).await?;
    assert_eq!(held.len(), 1);
    review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;

    let (doc, summary) = import(
        &mut tx,
        &env,
        &fam,
        "urn:synthetic-issuer-y",
        "reexport",
        encounter(BAD_END)?,
    )
    .await?;
    assert_eq!(summary.reasons.get("duplicate"), Some(&1), "{summary:?}");
    assert!(held_visits(&mut tx, doc).await?.is_empty());
    let visits = list_records(&mut tx, "visit", fam.profile("alex"), None, true).await?;
    assert_eq!(visits.len(), 1);
    Ok(())
}
