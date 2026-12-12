//! Doses taken or skipped (core-data-28) come back from a FHIR export as MedicationAdministration.
//! Synthetic Carmen Ortega bundle; one exported from Alex, imported into Carmen.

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
async fn an_exported_dose_and_skip_import_with_their_labels_and_reimport_once() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let spec = kinds::DOSE_EVENT;

    // Alex's two doses, rendered the way the export writes them.
    let src = SrcRef::New(SrcIn::manual(Some(fam.user("alex"))));
    let opts = WriteOptions::new("person", true);
    let mut exported = Vec::new();
    for raw in [
        json!({"medicine": "Synthetic sertraline", "dose_state": "taken", "scheduled_at": "2026-03-02T08:00:00Z",
               "occurred_at": "2026-03-02T08:20:00Z", "dose": "0.5", "unit": "tablet", "route": "oral"}),
        json!({"medicine": "Synthetic sertraline", "dose_state": "skipped", "scheduled_at": "2026-03-02T20:00:00Z",
               "reason": "felt sick"}),
    ] {
        let labels = ["mental_health".to_string()];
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
    assert_eq!(exported[0]["resourceType"], "MedicationAdministration");
    assert_eq!(exported[1]["status"], "not-done");

    let data = serde_json::to_vec(&bundle("carmen-doses", &exported))?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "carmen", &data, "doses.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;

    let carmen = fam.profile("carmen");
    let rows = log::list(&mut tx, spec, carmen, None, true, VersionView::Current).await?;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let skip = rows.iter().find(|r| r["dose_state"] == "skipped").expect("skip");
    assert_eq!(skip["occurred_at"], Value::Null, "a skip has no time taken");
    assert_eq!(skip["scheduled_at"], "2026-03-02T20:00:00Z");
    assert_eq!(skip["reason"], "felt sick");
    let taken = rows.iter().find(|r| r["dose_state"] == "taken").expect("taken");
    assert_eq!(taken["dose"], json!(0.5));
    assert_eq!(taken["unit"], "tablet");
    assert_eq!(taken["route"], "oral");
    assert_eq!(taken["occurred_at"], "2026-03-02T08:20:00Z");
    for row in &rows {
        assert_eq!(
            row["sensitivity"],
            json!(["mental_health"]),
            "the label travels with the dose"
        );
        assert_eq!(row["medicine"], "Synthetic sertraline");
    }
    assert!(
        log::list(&mut tx, spec, carmen, None, false, VersionView::All)
            .await?
            .is_empty()
    );

    // The same export again: nothing new. A changed dose at the source: a new version.
    let again = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "carmen",
        &[data.as_slice(), b"\n"].concat(),
        "doses-2.json",
        JSON,
    )
    .await?;
    let summary = import_fhir(&mut tx, &env.blobs, again).await?;
    assert_eq!(summary.accepted, 0, "{summary:?}");
    assert_eq!(
        log::list(&mut tx, spec, carmen, None, true, VersionView::All)
            .await?
            .len(),
        2
    );

    let mut changed = exported.clone();
    changed[0]["dosage"]["dose"]["value"] = json!(1);
    // An issuer omitting a label must not unprotect the held change or the new version.
    changed[0]["meta"]["security"] = json!([]);
    let data = serde_json::to_vec(&bundle("carmen-doses", &changed))?;
    let third = store_doc(&mut tx, &env.blobs, &fam, "carmen", &data, "doses-3.json", JSON).await?;
    let changed = import_fhir(&mut tx, &env.blobs, third).await?;
    assert_eq!(changed.reasons.get("conflict"), Some(&1), "{changed:?}");
    let held = review::list_items(
        &mut tx,
        &ItemQuery {
            document_id: Some(third),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?
    .into_iter()
    .find(|item| item.payload["record_kind"] == "dose_event")
    .expect("held dose");
    assert_eq!(held.payload["supersedes"], taken["id"]);
    assert_eq!(held.payload["record"]["sensitivity"], json!(["mental_health"]));
    assert!(ownhealth_core::documents::document_is_sensitive(&mut tx, third).await?);
    review::accept(&mut tx, held.id, fam.user("alex"), None).await?;
    let rows = log::list(&mut tx, spec, carmen, None, true, VersionView::Current).await?;
    assert_eq!(rows.len(), 2);
    let taken = rows.iter().find(|r| r["dose_state"] == "taken").expect("taken");
    assert_eq!(taken["dose"], json!(1));
    assert_eq!(taken["sensitivity"], json!(["mental_health"]));
    assert!(
        taken["supersedes"].is_string(),
        "a correction of the imported dose: {taken:?}"
    );
    assert_eq!(
        log::list(&mut tx, spec, carmen, None, true, VersionView::All)
            .await?
            .len(),
        3
    );
    Ok(())
}

#[tokio::test]
async fn an_administration_entered_in_error_is_not_imported() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let wrong = json!({
        "resourceType": "MedicationAdministration",
        "id": "carmen-dose-wrong",
        "status": "entered-in-error",
        "medicationCodeableConcept": {"text": "Synthetic paracetamol"},
        "subject": {"reference": "Patient/carmen-ortega"},
        "effectiveDateTime": "2026-03-02T08:00:00Z",
    });
    let mut past = wrong.clone();
    past["id"] = json!("old-dose");
    past["status"] = json!("completed");
    past["meta"] = json!({"tag": [{"system": "urn:ownhealth:lifecycle", "code": "superseded"}]});
    let data = serde_json::to_vec(&bundle("carmen-wrong", &[wrong, past]))?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "carmen", &data, "wrong.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;
    let rows = log::list(
        &mut tx,
        kinds::DOSE_EVENT,
        fam.profile("carmen"),
        None,
        true,
        VersionView::All,
    )
    .await?;
    assert!(rows.is_empty(), "{rows:?}");
    Ok(())
}
