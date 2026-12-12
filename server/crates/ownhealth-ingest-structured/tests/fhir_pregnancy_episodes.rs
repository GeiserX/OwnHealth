//! Pregnancy episodes (core-data-30) come back from a FHIR export as EpisodeOfCare, with their
//! uncertain start and the reproductive label. Synthetic Carmen Ortega bundle; one exported from
//! Alex, imported into Carmen.

mod common;

use chrono::NaiveDate;
use common::{Env, JSON, R, family, store_doc};
use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::provenance::{SrcIn, SrcRef};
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
async fn exported_pregnancies_import_with_their_precision_and_labels_and_no_other_episode_does() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let spec = kinds::PREGNANCY_EPISODE;
    let src = SrcRef::New(SrcIn::manual(Some(fam.user("alex"))));
    let opts = WriteOptions::new("person", true);
    let mut exported = Vec::new();
    for (raw, labels) in [
        (
            json!({"start_on": "2026-03-01", "start_precision": "month", "estimated_due_on": "2026-12-05",
                   "dating_source": "lmp", "note": "synthetic note"}),
            vec![],
        ),
        (
            json!({"start_on": "2024-01-01", "start_precision": "year", "ended_on": "2024-03-02",
                   "outcome": "miscarriage"}),
            vec!["mental_health".to_string()],
        ),
    ] {
        let written = log::add(
            &mut tx,
            spec,
            fam.profile("alex"),
            raw.as_object().expect("object"),
            &labels,
            &src,
            &opts,
        )
        .await?;
        let row = log::get(&mut tx, spec, fam.profile("alex"), written.id, true)
            .await?
            .expect("row");
        exported.push(log::fhir_resource(spec, &row));
    }
    assert_eq!(exported[0]["resourceType"], "EpisodeOfCare");
    assert_eq!(exported[0]["period"]["start"], "2026-03");
    assert_eq!(exported[1]["period"]["start"], "2024");
    assert_eq!(exported[1]["status"], "finished");
    // Another clinic's episode of care is not a pregnancy, whatever its dates.
    let physio = json!({"resourceType": "EpisodeOfCare", "id": "carmen-physio", "status": "active",
                        "type": [{"text": "Synthetic physiotherapy"}], "period": {"start": "2026-03-01"},
                        "patient": {"reference": "Patient/carmen-ortega"}});
    let mut entries = exported.clone();
    entries.push(physio);

    let data = serde_json::to_vec(&bundle("carmen-pregnancies", &entries))?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "carmen", &data, "pregnancies.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;
    assert!(ownhealth_core::documents::document_is_sensitive(&mut tx, doc).await?);

    let carmen = fam.profile("carmen");
    let rows = log::list(&mut tx, spec, carmen, None, true, VersionView::Current).await?;
    assert_eq!(rows.len(), 2, "the two pregnancies, not the physiotherapy: {rows:?}");
    let open = rows.iter().find(|r| r["ended_on"].is_null()).expect("open");
    assert_eq!(open["start_on"], "2026-03-01");
    assert_eq!(open["start_precision"], "month");
    assert_eq!(open["estimated_due_on"], "2026-12-05");
    assert_eq!(open["dating_source"], "lmp");
    assert_eq!(open["note"], "synthetic note");
    assert_eq!(open["sensitivity"], json!(["reproductive"]));
    let ended = rows.iter().find(|r| r["outcome"] == "miscarriage").expect("ended");
    assert_eq!(ended["start_precision"], "year");
    assert_eq!(ended["ended_on"], "2024-03-02");
    assert_eq!(ended["sensitivity"], json!(["mental_health", "reproductive"]));
    assert!(
        log::list(&mut tx, spec, carmen, None, false, VersionView::All)
            .await?
            .is_empty()
    );

    // The same export again: nothing new.
    let again = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "carmen",
        &[data.as_slice(), b"\n"].concat(),
        "pregnancies-2.json",
        JSON,
    )
    .await?;
    let summary = import_fhir(&mut tx, &env.blobs, again).await?;
    assert_eq!(summary.accepted, 0, "{summary:?}");

    // An issuer that drops every label still cannot import a pregnancy without one.
    let mut unlabelled = exported[0].clone();
    unlabelled["id"] = json!("carmen-pregnancy-unlabelled");
    unlabelled["meta"] = json!({});
    unlabelled["period"]["start"] = json!("2026-04");
    let data = serde_json::to_vec(&bundle("carmen-pregnancy-3", &[unlabelled]))?;
    let third = store_doc(&mut tx, &env.blobs, &fam, "carmen", &data, "pregnancies-3.json", JSON).await?;
    let summary = import_fhir(&mut tx, &env.blobs, third).await?;
    assert_eq!(summary.accepted, 1, "{summary:?}");
    assert!(ownhealth_core::documents::document_is_sensitive(&mut tx, third).await?);
    let rows = log::list(&mut tx, spec, carmen, None, true, VersionView::All).await?;
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(
        rows.iter().all(|r| r["sensitivity"]
            .as_array()
            .is_some_and(|l| l.contains(&json!("reproductive")))),
        "{rows:?}"
    );
    Ok(())
}
