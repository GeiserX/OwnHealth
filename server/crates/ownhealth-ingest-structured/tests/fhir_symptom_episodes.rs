//! Only marked observations represent symptom episodes. Synthetic import and review.

mod common;

use chrono::NaiveDate;
use common::{Env, JSON, R, family, store_doc};
use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::review::{self, ItemQuery};
use ownhealth_ingest_structured::fhir::import_fhir;
use ownhealth_ingest_structured::fhir::synthetic::ips_bundle;
use serde_json::{Value, json};

fn bundle(id: &str, extra: &[Value]) -> Value {
    ips_bundle(
        id,
        "Carmen",
        "Ortega",
        NaiveDate::from_ymd_opt(1955, 1, 30).unwrap_or_default(),
        false,
        extra,
    )
}

#[tokio::test]
async fn marked_observations_keep_precision_and_changed_episodes_wait_for_review() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let spec = kinds::SYMPTOM_EPISODE;
    let src = SrcRef::New(SrcIn::manual(Some(fam.user("alex"))));
    let opts = WriteOptions::new("person", true);
    let mut exported = Vec::new();
    for raw in [
        json!({"symptom":"Headache","started_on":"2026-03-02","intensity":0,"site":"Forehead",
            "scale":"0–10","triggers":["Light","Noise"],"note":"After lunch"}),
        json!({"symptom":"Headache","started_at":"2026-03-02T14:15:00Z","ended_at":"2026-03-02T14:30:00Z"}),
    ] {
        let written = log::add(
            &mut tx,
            spec,
            fam.profile("alex"),
            raw.as_object().expect("fields"),
            &["reproductive".into()],
            &src,
            &opts,
        )
        .await?;
        let row = log::get(&mut tx, spec, fam.profile("alex"), written.id, true)
            .await?
            .expect("episode");
        exported.push(log::fhir_resource(spec, &row));
    }
    assert_eq!(exported[0]["effectivePeriod"], json!({"start":"2026-03-02"}));
    assert_eq!(exported[0]["valueInteger"], 0);
    exported[0]["focus"] = json!([{"reference":"Condition/00000000-0000-0000-0000-000000000001"}]);
    let data = serde_json::to_vec(&bundle("carmen-episodes", &exported))?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "carmen", &data, "episodes.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;
    let pid = fam.profile("carmen");
    let rows = log::list(&mut tx, spec, pid, None, true, VersionView::Current).await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["ended_at"], "2026-03-02T14:30:00Z");
    assert_eq!(rows[1]["started_on"], "2026-03-02");
    assert!(rows[1]["started_at"].is_null());
    assert!(rows[1]["condition_id"].is_null());
    assert_eq!(rows[1]["site"], "Forehead");
    assert_eq!(rows[1]["scale"], "0–10");
    assert_eq!(rows[1]["intensity"], 0);
    assert_eq!(rows[1]["note"], "After lunch");
    assert_eq!(rows[1]["triggers"], json!(["Light", "Noise"]));
    assert!(
        log::list(&mut tx, spec, pid, None, false, VersionView::All)
            .await?
            .is_empty()
    );

    // The second item is unchanged. The first has an end date and no longer includes labels.
    exported[0]["effectivePeriod"]["end"] = json!("2026-03-03");
    exported[0]["meta"]["security"] = json!([]);
    let data = serde_json::to_vec(&bundle("carmen-episodes", &exported))?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "carmen", &data, "updated.json", JSON).await?;
    let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!(summary.reasons.get("conflict"), Some(&1), "{summary:?}");
    let held = review::list_items(
        &mut tx,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?
    .into_iter()
    .find(|i| i.payload["record_kind"] == spec.kind)
    .expect("held change");
    assert_eq!(held.payload["supersedes"], rows[1]["id"]);
    assert_eq!(held.payload["record"]["sensitivity"], json!(["reproductive"]));
    review::accept(&mut tx, held.id, fam.user("alex"), None).await?;
    let current = log::list(&mut tx, spec, pid, None, true, VersionView::Current).await?;
    assert_eq!(current.len(), 2);
    assert_eq!(current[1]["ended_on"], "2026-03-03");
    assert_eq!(current[1]["sensitivity"], json!(["reproductive"]));
    assert_eq!(
        log::list(&mut tx, spec, pid, None, true, VersionView::All).await?.len(),
        3
    );
    Ok(())
}
