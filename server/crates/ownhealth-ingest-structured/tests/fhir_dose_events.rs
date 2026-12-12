//! Health log records come back from a FHIR export: doses taken or skipped (core-data-28) as
//! MedicationAdministration, devices in or on the body (core-data-33) as Device.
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

#[tokio::test]
async fn upstream_changes_after_local_correction_or_retraction_wait_for_review() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let pid = fam.profile("carmen");
    let spec = kinds::DOSE_EVENT;
    let administrations = |at: &str| {
        ["corrected", "retracted"].map(|id| {
            json!({
                "resourceType":"MedicationAdministration", "id":id, "status":"completed",
                "medicationCodeableConcept":{"text":id}, "subject":{"reference":"Patient/carmen-ortega"},
                "effectiveDateTime":at,
            })
        })
    };
    let original = serde_json::to_vec(&bundle("carmen-log", &administrations("2026-03-02T08:00:00Z")))?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "carmen", &original, "original.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;
    let rows = log::list(&mut tx, spec, pid, None, true, VersionView::Current).await?;
    let id = |name: &str| {
        rows.iter().find(|r| r["medicine"] == name).expect("imported")["id"]
            .as_str()
            .expect("id")
            .parse::<uuid::Uuid>()
            .expect("uuid")
    };
    let src = SrcRef::New(SrcIn::manual(Some(fam.user("alex"))));
    let mut fixed = id("corrected");
    for note in ["first", "second"] {
        fixed = log::correct(
            &mut tx,
            spec,
            pid,
            fixed,
            json!({"note":note}).as_object().expect("patch"),
            None,
            &src,
            &WriteOptions::new("person", true),
            "local edit",
        )
        .await?
        .id;
    }
    log::retract(&mut tx, spec, pid, id("retracted"), "duplicate").await?;
    let changed = serde_json::to_vec(&bundle("carmen-log", &administrations("2026-03-02T08:30:00Z")))?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "carmen", &changed, "changed.json", JSON).await?;
    let result = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!(result.reasons.get("conflict"), Some(&2), "{result:?}");
    let current = log::list(&mut tx, spec, pid, None, true, VersionView::Current).await?;
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["id"], json!(fixed));
    let held = review::list_items(
        &mut tx,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?;
    let replacement = held
        .iter()
        .find(|i| i.payload["supersedes"] == json!(fixed))
        .expect("targets latest edit");
    review::accept(&mut tx, replacement.id, fam.user("alex"), None).await?;
    let current = log::list(&mut tx, spec, pid, None, true, VersionView::Current).await?;
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["supersedes"], json!(fixed));
    assert_eq!(current[0]["occurred_at"], "2026-03-02T08:30:00Z");
    Ok(())
}

#[tokio::test]
async fn a_bundled_medication_supplies_the_dose_name_and_labels() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let pid = fam.profile("carmen");
    let dose = json!({"resourceType":"MedicationAdministration","id":"by-ref","status":"completed",
        "subject":{"reference":"Patient/carmen-ortega"}, "medicationReference":{"reference":"Medication/m"},
        "effectiveDateTime":"2026-03-02T08:00:00Z"});
    let med = json!({"resourceType":"Medication","id":"m","code":{"text":"Synthetic course"},
        "meta":{"security":[{"code":"MH"}]}});
    let mut missing = dose.clone();
    missing["id"] = json!("unresolved");
    missing["medicationReference"]["reference"] = json!("Medication/missing");
    let data = serde_json::to_vec(&bundle("carmen-by-ref", &[dose, med, missing]))?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "carmen", &data, "by-ref.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;
    let rows = log::list(&mut tx, kinds::DOSE_EVENT, pid, None, true, VersionView::Current).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["medicine"], "Synthetic course");
    assert_eq!(rows[0]["sensitivity"], json!(["mental_health"]));
    assert!(rows[0]["course_id"].is_null());
    assert!(
        review::list_items(
            &mut tx,
            &ItemQuery {
                document_id: Some(doc),
                ..ItemQuery::default()
            }
        )
        .await?
        .iter()
        .any(|i| i.payload["resource"]["id"] == "unresolved")
    );
    Ok(())
}

#[tokio::test]
async fn exported_devices_of_one_model_reimport_apart_and_a_bare_device_stays_context() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let spec = kinds::DEVICE_USE;
    let alex = fam.profile("alex");
    let src = SrcRef::New(SrcIn::manual(Some(fam.user("alex"))));
    let opts = WriteOptions::new("person", false);
    let device = |identifier: &str, placed: &str| {
        json!({"device_type": "Neurostimulator", "manufacturer": "Synthetic Medical", "model": "SM-100",
               "identifier": identifier, "site": "lower back", "placed_on": placed})
    };
    let first = log::add(
        &mut tx,
        spec,
        alex,
        device("SN-A", "2024-05-02").as_object().expect("object"),
        &[],
        &src,
        &opts,
    )
    .await?;
    for (identifier, placed) in [("SN-B", "2024-05-02"), ("SN-C", "2026-03-01")] {
        log::add(
            &mut tx,
            spec,
            alex,
            device(identifier, placed).as_object().expect("object"),
            &[],
            &src,
            &opts,
        )
        .await?;
    }
    let removal = json!({"removed_on": "2026-03-01"});
    log::correct(
        &mut tx,
        spec,
        alex,
        first.id,
        removal.as_object().expect("object"),
        None,
        &src,
        &opts,
        "replaced",
    )
    .await?;

    // Rendered the way the export writes them: every version, with its lifecycle tag and patient.
    let mut exported = Vec::new();
    for row in log::list(&mut tx, spec, alex, None, false, VersionView::All).await? {
        let mut resource = log::fhir_resource(spec, &row);
        resource["patient"] = json!({"reference": "Patient/carmen-ortega"});
        resource["meta"]["tag"] = json!([{"system": "urn:ownhealth:lifecycle", "code": row["status"]}]);
        exported.push(resource);
    }
    assert_eq!(exported.len(), 4);
    // A device of the sender's lab, not affixed to anyone, is context for the others.
    exported.push(json!({"resourceType": "Device", "id": "lab-analyser", "type": {"text": "Synthetic analyser"}}));

    let data = serde_json::to_vec(&bundle("carmen-devices", &exported))?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "carmen", &data, "devices.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;
    let carmen = fam.profile("carmen");
    let rows = log::list(&mut tx, spec, carmen, None, false, VersionView::All).await?;
    assert_eq!(
        rows.len(),
        3,
        "the current version of each device, no analyser: {rows:?}"
    );
    let by = |identifier: &str| -> Vec<&serde_json::Map<String, Value>> {
        rows.iter().filter(|r| r["identifier"] == identifier).collect()
    };
    let a = by("SN-A");
    assert_eq!(a.len(), 1);
    assert_eq!(a[0]["placed_on"], "2024-05-02");
    assert_eq!(a[0]["removed_on"], "2026-03-01");
    assert_eq!(
        by("SN-B")[0]["removed_on"],
        Value::Null,
        "the twin device is still in place"
    );
    assert_eq!(by("SN-C")[0]["placed_on"], "2026-03-01");
    for row in &rows {
        assert_eq!(row["model"], "SM-100");
        assert_eq!(row["site"], "lower back");
    }

    let again = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "carmen",
        &[data.as_slice(), b"\n"].concat(),
        "devices-2.json",
        JSON,
    )
    .await?;
    let summary = import_fhir(&mut tx, &env.blobs, again).await?;
    assert_eq!(summary.accepted, 0, "{summary:?}");
    assert_eq!(
        log::list(&mut tx, spec, carmen, None, false, VersionView::All)
            .await?
            .len(),
        3
    );
    Ok(())
}
