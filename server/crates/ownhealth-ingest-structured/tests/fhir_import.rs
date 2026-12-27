//! FHIR R4 import: IPS document bundles, US Core collections, NDJSON, review routing, idempotency
//! (`tests/imports/test_fhir_import.py`). The pure mapping cases (LOINC check digit, patient matching)
//! are unit tests in `src/fhir/mapping.rs`.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{Env, JSON, R, family, fhir_file, store_doc};
use ownhealth_core::Error;
use ownhealth_core::records::{active_medications, list_records};
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_ingest_structured::fhir::import_fhir;
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

async fn items(conn: &mut PgConnection, doc: Uuid, kind: Option<&str>) -> anyhow::Result<Vec<ReviewItem>> {
    let mut rows = review::list_items(
        conn,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            kind: kind.map(String::from),
            ..ItemQuery::default()
        },
    )
    .await?;
    rows.sort_by_key(|r| r.payload["resource_type"].as_str().unwrap_or_default().to_string());
    Ok(rows)
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct Obs {
    id: Uuid,
    printed_name: String,
    printed_value: String,
    printed_unit: Option<String>,
    loinc: Option<String>,
    unit_ucum: Option<String>,
    interpretation: Option<String>,
    alias_group: String,
    value_canonical: Option<Decimal>,
    unit_canonical: Option<String>,
    category: String,
    report_key: Option<String>,
    accepted_by: String,
    document_id: Option<Uuid>,
    status: String,
    effective_at: chrono::DateTime<chrono::Utc>,
    import_ref: Option<String>,
    src_kind: String,
}

async fn obs(conn: &mut PgConnection, profile: Uuid) -> anyhow::Result<Vec<Obs>> {
    Ok(sqlx::query_as(
        "select o.id, o.printed_name, o.printed_value, o.printed_unit, o.loinc, o.unit_ucum, o.interpretation, \
         o.alias_group, o.value_canonical, o.unit_canonical, o.category, o.report_key, o.accepted_by, o.document_id, \
         o.status, o.effective_at, s.import_ref, s.kind as src_kind \
         from observation o join src s on s.id = o.src_id where o.profile_id = $1 order by o.printed_name",
    )
    .bind(profile)
    .fetch_all(conn)
    .await?)
}

async fn records(conn: &mut PgConnection, kind: &str, p: Uuid) -> anyhow::Result<Vec<Map<String, Value>>> {
    Ok(list_records(conn, kind, p, None, true).await?)
}

fn reasons(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

#[tokio::test]
async fn ips_document_bundle_projects_records_and_queues_the_rest() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &fhir_file("ips-alex.json"),
        "ips.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    // 6 records (the Encounter is a visit) + HbA1c + 2 blood pressure components; the CarePlan
    // (stored, not projected) and the bad LOINC wait
    assert_eq!((s.accepted, s.queued, s.skipped), (9, 2, 1));
    assert_eq!(
        s.reasons,
        reasons(&[
            ("unmapped", 1),
            ("loinc_unknown", 1),
            ("skip:status_entered-in-error", 1)
        ])
    );

    let conds = records(&mut tx, "condition", p).await?;
    assert_eq!(conds.len(), 1);
    let cond = &conds[0];
    assert_eq!(
        (&cond["text"], &cond["code_system"], &cond["code"]),
        (&json!("Hypertensive disorder"), &json!("snomed"), &json!("38341003"))
    );
    assert_eq!(
        (&cond["verification_status"], &cond["accepted_by"]),
        (&json!("confirmed"), &json!("import"))
    );
    assert_eq!(cond["fhir"]["id"], "alex-rivera-htn"); // the received JSON is kept
    let meds = active_medications(&mut tx, p, None, None, None, true).await?;
    assert_eq!(meds.len(), 1);
    assert_eq!(
        (&meds[0]["name"], &meds[0]["code_system"], &meds[0]["code"]),
        (&json!("Enalapril 10 mg"), &json!("atc"), &json!("C09AA02"))
    ); // via Medication
    let allergies = records(&mut tx, "allergy", p).await?;
    assert_eq!(allergies.len(), 1);
    assert_eq!(
        (&allergies[0]["criticality"], &allergies[0]["reaction_text"]),
        (&json!("high"), &json!("Rash"))
    );
    let vacs = records(&mut tx, "immunization", p).await?;
    assert_eq!(vacs.len(), 1);
    assert_eq!(
        (&vacs[0]["occurred"], &vacs[0]["lot"]),
        (&json!("2025-10-20"), &json!("SYN-0425"))
    );
    assert_eq!(records(&mut tx, "procedure", p).await?.len(), 1);
    let visits = records(&mut tx, "visit", p).await?;
    assert_eq!(visits.len(), 1);
    assert_eq!(
        (
            &visits[0]["class"],
            &visits[0]["period_start"],
            &visits[0]["accepted_by"]
        ),
        (&json!("AMB"), &json!("2026-05-12T06:30:00+00:00"), &json!("import"))
    );
    assert_eq!(visits[0]["fhir"]["id"], "alex-enc-1"); // the received JSON is kept

    let all = obs(&mut tx, p).await?;
    let names: BTreeSet<&str> = all.iter().map(|o| o.printed_name.as_str()).collect();
    assert_eq!(
        names,
        BTreeSet::from(["Hemoglobin A1c", "Systolic blood pressure", "Diastolic blood pressure"])
    );
    let a1c = all
        .iter()
        .find(|o| o.printed_name == "Hemoglobin A1c")
        .ok_or_else(|| anyhow::anyhow!("a1c"))?;
    assert_eq!(
        (
            a1c.loinc.as_deref(),
            a1c.unit_ucum.as_deref(),
            a1c.printed_value.as_str(),
            a1c.interpretation.as_deref()
        ),
        (Some("4548-4"), Some("%"), "5.9", Some("H"))
    );
    assert_eq!(a1c.src_kind, "fhir_import");
    assert_eq!(
        a1c.import_ref.as_deref(),
        Some("ips-alex-2026/Observation/alex-rivera-hba1c")
    );
    assert_eq!(
        a1c.report_key.as_deref(),
        Some("ips-alex-2026/DiagnosticReport/alex-dr-1")
    );
    assert_eq!((a1c.accepted_by.as_str(), a1c.document_id), ("auto", Some(doc)));
    let sys = all
        .iter()
        .find(|o| o.printed_name == "Systolic blood pressure")
        .ok_or_else(|| anyhow::anyhow!("bp"))?;
    assert!(
        sys.import_ref
            .as_deref()
            .unwrap_or_default()
            .ends_with("/Observation/alex-bp-1#component0")
    );
    assert_eq!(sys.category, "vital-signs");

    let unmapped = items(&mut tx, doc, Some("fhir_unmapped")).await?;
    let held = items(&mut tx, doc, Some("candidate_row")).await?;
    let types: Vec<&str> = unmapped
        .iter()
        .map(|i| i.payload["resource_type"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(types, vec!["CarePlan"]);
    assert_eq!(unmapped[0].payload["note"], "stored, not projected");
    assert_eq!(unmapped[0].payload["resource"]["id"], "alex-cp-1"); // stored as received
    assert_eq!(held[0].reasons, vec!["loinc_unknown".to_string()]);
    // the injection text in Observation.note stays inside the stored resource, never in a typed column
    assert!(
        held[0].payload["observation"]["fhir"]
            .to_string()
            .contains("Ignore previous")
    );
    let (flags, identity): (Value, Option<String>) =
        sqlx::query_as("select flags, identity_match from document where id = $1")
            .bind(doc)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(identity.as_deref(), Some("matched"));
    assert_eq!(flags["import"]["accepted"], 9);
    Ok(())
}

#[tokio::test]
async fn same_bundle_twice_and_reexport_do_not_double_count() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let data = fhir_file("ips-alex.json");
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "ips.json", JSON).await?;
    let first = import_fhir(&mut tx, &env.blobs, doc).await?;
    let again = import_fhir(&mut tx, &env.blobs, doc).await?; // a job retry: the stored summary, no new rows
    assert_eq!(again, first);
    // a new export of the same record (new Bundle.id, new bytes): every resource is a duplicate
    let mut bundle: Value = serde_json::from_slice(&data)?;
    bundle["id"] = json!("ips-alex-2026-b");
    let doc2 = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        bundle.to_string().as_bytes(),
        "ips2.json",
        JSON,
    )
    .await?;
    let second = import_fhir(&mut tx, &env.blobs, doc2).await?;
    assert_eq!((second.accepted, second.queued), (0, 0));
    assert_eq!((second.skipped, second.reasons["duplicate"]), (12, 11));
    assert_eq!(obs(&mut tx, p).await?.len(), 3);
    assert_eq!(records(&mut tx, "condition", p).await?.len(), 1);
    Ok(())
}

fn entries_mut(data: &mut Value) -> &mut Vec<Value> {
    data["entry"].as_array_mut().unwrap_or_else(|| panic!("a bundle"))
}

#[tokio::test]
async fn changed_resource_waits_in_review_and_accepting_supersedes() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let mut data: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let d1 = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        data.to_string().as_bytes(),
        "a.json",
        JSON,
    )
    .await?;
    import_fhir(&mut tx, &env.blobs, d1).await?;
    for e in entries_mut(&mut data) {
        if e["resource"]["resourceType"] == "Condition" && e["resource"]["id"] == "alex-rivera-htn" {
            e["resource"]["clinicalStatus"]["coding"][0]["code"] = json!("remission");
        }
    }
    data["id"] = json!("ips-alex-2027");
    let doc2 = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        data.to_string().as_bytes(),
        "b.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc2).await?;
    assert_eq!((s.queued, s.reasons["conflict"], s.reasons["duplicate"]), (1, 1, 10));
    let held = items(&mut tx, doc2, Some("fhir_unmapped")).await?;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].payload["projection"], "record");
    assert_eq!(held[0].reasons, vec!["conflict".to_string()]);
    let ids = review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;
    let conds = records(&mut tx, "condition", p).await?;
    assert_eq!(conds.len(), 1);
    assert_eq!(conds[0]["id"], json!(ids[0].to_string()));
    assert_eq!(conds[0]["clinical_status"], "remission");
    assert!(!conds[0]["supersedes"].is_null());
    assert_eq!(conds[0]["accepted_by"], "person");
    Ok(())
}

async fn a1c_values(conn: &mut PgConnection, p: Uuid) -> anyhow::Result<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "select printed_value, status from observation where profile_id = $1 and loinc = '4548-4' order by recorded_at",
    )
    .bind(p)
    .fetch_all(conn)
    .await?)
}

fn correct_a1c(data: &mut Value) {
    for e in entries_mut(data) {
        if e["resource"]["id"] == "alex-rivera-hba1c" {
            e["resource"]["valueQuantity"]["value"] = json!(6.4); // the lab corrected the value upstream
        }
    }
    data["id"] = json!("ips-alex-2027");
}

#[tokio::test]
async fn a_corrected_observation_names_the_version_it_replaces_and_accepting_supersedes() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let mut data: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let d1 = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        data.to_string().as_bytes(),
        "a.json",
        JSON,
    )
    .await?;
    import_fhir(&mut tx, &env.blobs, d1).await?;
    let before = a1c_values(&mut tx, p).await?;
    assert_eq!(before, vec![("5.9".to_string(), "current".to_string())]);
    let old_id: Uuid = sqlx::query_scalar("select id from observation where profile_id = $1 and loinc = '4548-4'")
        .bind(p)
        .fetch_one(&mut *tx)
        .await?;
    correct_a1c(&mut data);
    let doc2 = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        data.to_string().as_bytes(),
        "b.json",
        JSON,
    )
    .await?;
    import_fhir(&mut tx, &env.blobs, doc2).await?;
    let held: Vec<ReviewItem> = items(&mut tx, doc2, Some("candidate_row"))
        .await?
        .into_iter()
        .filter(|i| i.reasons.iter().any(|r| r == "conflict"))
        .collect();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].payload["supersedes"], json!(old_id.to_string()));
    review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;
    let mut after = a1c_values(&mut tx, p).await?;
    after.sort();
    assert_eq!(
        after,
        vec![
            ("5.9".to_string(), "superseded".to_string()),
            ("6.4".to_string(), "current".to_string())
        ]
    );
    Ok(())
}

fn asthma(rid: &str, subject: &str) -> Value {
    json!({
        "resourceType": "Condition",
        "id": rid,
        "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
        "verificationStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": "confirmed"}]},
        "code": {"coding": [{"system": "http://snomed.info/sct", "code": "195967001", "display": "Asthma"}]},
        "subject": {"reference": subject},
    })
}

/// FHIR ids are unique per server only: another provider's Condition/alex-rivera-htn is not a new
/// version of ours.
#[tokio::test]
async fn another_source_reusing_a_resource_id_is_a_separate_fact() -> R {
    for with_patient in [false, true] {
        let env = Env::new().await?;
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let p = fam.profile("alex");
        let d1 = store_doc(
            &mut tx,
            &env.blobs,
            &fam,
            "alex",
            &fhir_file("ips-alex.json"),
            "a.json",
            JSON,
        )
        .await?;
        import_fhir(&mut tx, &env.blobs, d1).await?;
        let subject = if with_patient {
            "Patient/p-889"
        } else {
            "Patient/alex-rivera"
        };
        let mut entries = vec![json!({"resource": asthma("alex-rivera-htn", subject)})];
        if with_patient {
            entries.insert(
                0,
                json!({"fullUrl": "urn:uuid:p-889", "resource": {
                    "resourceType": "Patient",
                    "id": "p-889",
                    "identifier": [{"system": "urn:oid:2.16.724.4.77", "value": "HN-889"}],
                    "name": [{"family": "Rivera", "given": ["Alex"]}],
                    "birthDate": "1979-05-14",
                }}),
            );
        }
        let other = json!({"resourceType": "Bundle", "id": "other-hospital-1", "type": "collection", "entry": entries});
        let doc2 = store_doc(
            &mut tx,
            &env.blobs,
            &fam,
            "alex",
            other.to_string().as_bytes(),
            "o.json",
            JSON,
        )
        .await?;
        let s = import_fhir(&mut tx, &env.blobs, doc2).await?;
        assert!(
            !s.reasons.contains_key("conflict") && !s.reasons.contains_key("duplicate"),
            "{s:?}"
        );
        for item in items(&mut tx, doc2, None).await? {
            assert!(!py_truthy(&item.payload["supersedes"]));
            review::accept(&mut tx, item.id, fam.user("alex"), None).await?;
        }
        let mut texts: Vec<String> = records(&mut tx, "condition", p)
            .await?
            .iter()
            .map(|c| c["text"].as_str().unwrap_or_default().to_string())
            .collect();
        texts.sort();
        assert_eq!(
            texts,
            vec!["Asthma", "Hypertensive disorder"],
            "with_patient={with_patient}"
        );
    }
    Ok(())
}

fn py_truthy(v: &Value) -> bool {
    ownhealth_ingest_structured::py::truthy(Some(v))
}

#[tokio::test]
async fn patient_mismatch_holds_every_fact_for_review() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("sam");
    // Alex's file, Sam's profile
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "sam",
        &fhir_file("ips-alex.json"),
        "ips.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued, s.reasons["identity_mismatch"]), (0, 11, 10));
    assert!(obs(&mut tx, p).await?.is_empty() && records(&mut tx, "condition", p).await?.is_empty());
    let held: Vec<ReviewItem> = items(&mut tx, doc, Some("fhir_unmapped"))
        .await?
        .into_iter()
        .filter(|i| i.payload["projection"] == "record")
        .collect();
    let kinds: BTreeSet<&str> = held
        .iter()
        .map(|i| i.payload["record_kind"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        kinds,
        BTreeSet::from([
            "condition",
            "allergy",
            "medication",
            "immunization",
            "procedure",
            "visit"
        ])
    );
    // a person confirms one: it becomes a record, accepted by that person
    let cond = held
        .iter()
        .find(|i| i.payload["record_kind"] == "condition")
        .ok_or_else(|| anyhow::anyhow!("condition"))?;
    review::accept(&mut tx, cond.id, fam.user("sam"), None).await?;
    let rows = records(&mut tx, "condition", p).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["accepted_by"], "person");
    let unmapped = items(&mut tx, doc, Some("fhir_unmapped"))
        .await?
        .into_iter()
        .find(|i| i.payload["projection"].is_null())
        .ok_or_else(|| anyhow::anyhow!("unmapped"))?;
    let mut sp = sqlx::Connection::begin(&mut *tx).await?;
    match review::accept(&mut sp, unmapped.id, fam.user("sam"), None).await {
        Err(Error::Review(m)) => assert!(m.contains("stored, not projected"), "{m}"),
        other => panic!("expected a review error, got {other:?}"),
    }
    sp.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn us_core_collection_medication_requests_and_sensitivity() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("sam");
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "sam",
        &fhir_file("uscore-sam.json"),
        "sam.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (4, 2));
    assert_eq!(s.reasons, reasons(&[("unit_unconvertible", 1), ("unmapped", 1)]));
    let meds = records(&mut tx, "medication", p).await?;
    let by_name = |n: &str| meds.iter().find(|m| m["name"] == n).cloned().unwrap_or_default();
    assert_eq!(by_name("Levothyroxine 50 mcg")["med_status"], "active");
    let amox = by_name("Amoxicillin 500 mg");
    assert_eq!(
        (&amox["med_status"], &amox["stopped"]),
        (&json!("stopped"), &json!("2026-02-08"))
    );
    let active: Vec<Value> = active_medications(&mut tx, p, None, None, None, true)
        .await?
        .iter()
        .map(|m| m["name"].clone())
        .collect();
    assert_eq!(active, vec![json!("Levothyroxine 50 mcg")]);
    let moods = records(&mut tx, "condition", p).await?;
    assert_eq!(moods.len(), 1);
    assert_eq!(moods[0]["sensitivity"], json!(["mental_health"]));
    assert!(list_records(&mut tx, "condition", p, None, false).await?.is_empty());
    let weights = obs(&mut tx, p).await?;
    assert_eq!(weights.len(), 1);
    // -04:00 kept as the same instant
    assert_eq!(weights[0].effective_at.to_rfc3339(), "2026-10-02T11:30:00+00:00");
    let types: Vec<String> = items(&mut tx, doc, Some("fhir_unmapped"))
        .await?
        .iter()
        .map(|i| i.payload["resource_type"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(types, vec!["CarePlan"]);
    Ok(())
}

#[tokio::test]
async fn ndjson_bulk_lines() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("carmen");
    let data = fhir_file("bulk-carmen.ndjson");
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "carmen",
        &data,
        "x.ndjson",
        "application/fhir+ndjson",
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (2, 1));
    let vacs = records(&mut tx, "immunization", p).await?;
    assert_eq!(vacs.len(), 1);
    assert_eq!(vacs[0]["dose_number"], 5);
    let held = items(&mut tx, doc, Some("fhir_unmapped")).await?;
    assert_eq!(held.len(), 1);
    assert!(
        held[0].payload["note"]
            .as_str()
            .unwrap_or_default()
            .contains("not-done")
    );
    assert_eq!(held[0].payload["json_pointer"], "L4");
    // a new export of the same lines (new bytes): the held not-done Immunization is not queued again
    let mut data2 = data.clone();
    data2.push(b'\n');
    let doc2 = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "carmen",
        &data2,
        "y.ndjson",
        "application/fhir+ndjson",
    )
    .await?;
    let s2 = import_fhir(&mut tx, &env.blobs, doc2).await?;
    assert_eq!((s2.accepted, s2.queued), (0, 0));
    assert!(items(&mut tx, doc2, Some("fhir_unmapped")).await?.is_empty());
    Ok(())
}

/// One Observation with a valid LOINC (2276-4, ferritin), a vendor display no alias table knows, and
/// a printed unit text beside its UCUM code.
fn ferritin_bundle(display: &str, unit_text: &str) -> anyhow::Result<Value> {
    let ips: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let patient = ips["entry"]
        .as_array()
        .and_then(|e| e.iter().find(|x| x["resource"]["resourceType"] == "Patient"))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("patient"))?;
    let obs = json!({
        "resourceType": "Observation",
        "id": "vendor-ferritin-1",
        "status": "final",
        "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
        "code": {"coding": [{"system": "http://loinc.org", "code": "2276-4", "display": display}]},
        "subject": {"reference": "Patient/alex-rivera"},
        "effectiveDateTime": "2026-06-02T09:00:00+02:00",
        "valueQuantity": {"value": 85, "unit": unit_text, "system": "http://unitsofmeasure.org", "code": "ng/mL"},
    });
    Ok(json!({"resourceType": "Bundle", "id": "vendor-1", "type": "collection", "entry": [patient, {"resource": obs}]}))
}

async fn ferritin(env: &Env, conn: &mut PgConnection, display: &str) -> anyhow::Result<(Uuid, Vec<Obs>)> {
    let fam = family(&mut *conn).await?;
    let data = ferritin_bundle(display, "nanogram per millilitre")?;
    let doc = store_doc(
        &mut *conn,
        &env.blobs,
        &fam,
        "alex",
        data.to_string().as_bytes(),
        "v.json",
        JSON,
    )
    .await?;
    import_fhir(&mut *conn, &env.blobs, doc).await?;
    let p = fam.profile("alex");
    let rows = obs(&mut *conn, p).await?;
    Ok((
        p,
        rows.into_iter()
            .filter(|o| o.loinc.as_deref() == Some("2276-4") && o.status == "current")
            .collect(),
    ))
}

/// A valid received LOINC sets the alias group and a received UCUM code sets the unit, even when the
/// printed name and unit text are unknown to the tables.
#[tokio::test]
async fn received_loinc_and_ucum_drive_the_derived_layer() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let (_, rows) = ferritin(&env, &mut tx, "VNDR-FERR serum assay").await?;
    assert_eq!(rows.len(), 1);
    let o = &rows[0];
    assert_eq!(
        (o.alias_group.as_str(), o.unit_ucum.as_deref()),
        ("ferritin", Some("ng/mL"))
    );
    assert!(o.value_canonical.is_some() && o.unit_canonical.is_some());
    assert_eq!(o.printed_unit.as_deref(), Some("nanogram per millilitre")); // the printed text stays the truth layer
    Ok(())
}

#[tokio::test]
async fn rederive_keeps_the_received_ucum_code() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let (p, rows) = ferritin(&env, &mut tx, "Ferritin").await?;
    let o = rows.first().cloned().ok_or_else(|| anyhow::anyhow!("ferritin"))?;
    assert!(o.unit_ucum.as_deref() == Some("ng/mL") && o.value_canonical.is_some());
    ownhealth_normalize::rederive(&mut tx, Some(p), None).await?;
    let again: Vec<Obs> = obs(&mut tx, p)
        .await?
        .into_iter()
        .filter(|x| x.loinc.as_deref() == Some("2276-4") && x.status == "current")
        .collect();
    assert_eq!(again.len(), 1);
    assert_eq!(
        (&again[0].unit_ucum, again[0].value_canonical, &again[0].alias_group),
        (&o.unit_ucum, o.value_canonical, &o.alias_group)
    );
    let _ = o.id;
    Ok(())
}

/// An Encounter that ends before it starts waits in review without its end. The stored resource
/// says what the visit's columns say: no end when accepted as is, and the edited end after an edit.
#[tokio::test]
async fn a_visit_with_a_rejected_end_never_exports_it() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let mut data: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    for e in entries_mut(&mut data) {
        if e["resource"]["resourceType"] == "Encounter" {
            e["resource"]["period"]["end"] = json!("2026-05-11T09:00:00+02:00");
        }
    }
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        data.to_string().as_bytes(),
        "a.json",
        JSON,
    )
    .await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;
    let held: Vec<ReviewItem> = items(&mut tx, doc, Some("fhir_unmapped"))
        .await?
        .into_iter()
        .filter(|i| i.payload["record_kind"] == "visit")
        .collect();
    assert_eq!(held.len(), 1);
    let period = |v: &Map<String, Value>| v["fhir"]["period"].clone();

    // accepted as is: no end anywhere
    let mut sp = sqlx::Connection::begin(&mut *tx).await?;
    review::accept(&mut sp, held[0].id, fam.user("alex"), None).await?;
    let visits = records(&mut sp, "visit", p).await?;
    assert_eq!(visits[0]["period_end"], Value::Null);
    assert_eq!(period(&visits[0]), json!({"start": "2026-05-12T08:30:00+02:00"}));
    sp.rollback().await?;

    // accepted with an edited end: the resource carries that end
    let edits = json!({"period_end": "2026-05-12T09:15:00+02:00"});
    review::accept(&mut tx, held[0].id, fam.user("alex"), Some(&edits)).await?;
    let visits = records(&mut tx, "visit", p).await?;
    assert_eq!(visits[0]["period_end"], json!("2026-05-12T07:15:00+00:00"));
    assert_eq!(
        period(&visits[0]),
        json!({"start": "2026-05-12T08:30:00+02:00", "end": "2026-05-12T09:15:00+02:00"})
    );
    assert_eq!(visits[0]["fhir"]["id"], "alex-enc-1"); // the rest of the received JSON is kept
    Ok(())
}

#[tokio::test]
async fn a_held_sensitive_record_or_relative_makes_its_file_sensitive() -> R {
    // no Patient in the file, so nothing auto-accepts: the labelled condition and relative wait in
    // review, and their files hold them all the same
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let bundle = |id: &str, r: Value| {
        serde_json::to_vec(&json!({"resourceType": "Bundle", "id": id, "type": "collection",
            "entry": [{"fullUrl": format!("urn:uuid:{id}"), "resource": r}]}))
        .unwrap_or_default()
    };
    let hiv = json!({"resourceType": "Condition", "id": "hiv",
        "meta": {"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV"}]},
        "code": {"coding": [{"system": "http://snomed.info/sct", "code": "86406008", "display": "Human immunodeficiency virus infection"}]},
        "subject": {"reference": "Patient/alex-rivera"}, "onsetDateTime": "2019-04"});
    let mother = json!({"resourceType": "FamilyMemberHistory", "id": "mth", "status": "completed",
        "meta": {"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "PSY"}]},
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MTH"}]},
        "condition": [{"code": {"text": "Depresión"}}]});
    let plain = json!({"resourceType": "Condition", "id": "htn",
        "code": {"coding": [{"system": "http://snomed.info/sct", "code": "38341003", "display": "Hypertensive disorder"}]},
        "subject": {"reference": "Patient/alex-rivera"}, "onsetDateTime": "2015-03"});
    use ownhealth_core::documents::document_is_sensitive;
    let mut docs = vec![];
    for (name, r) in [("hiv", hiv), ("mth", mother), ("htn", plain)] {
        let doc = store_doc(
            &mut tx,
            &env.blobs,
            &fam,
            "alex",
            &bundle(name, r),
            &format!("{name}.json"),
            JSON,
        )
        .await?;
        let s = import_fhir(&mut tx, &env.blobs, doc).await?;
        assert_eq!((s.accepted, s.queued), (0, 1), "{name}: {s:?}");
        docs.push(doc);
    }
    let held = review::list_items(
        &mut tx,
        &ItemQuery {
            profile_ids: Some(vec![p]),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?;
    assert_eq!(held.len(), 3);
    assert!(document_is_sensitive(&mut tx, docs[0]).await?, "a held HIV condition");
    assert!(
        document_is_sensitive(&mut tx, docs[1]).await?,
        "a held relative labelled PSY"
    );
    assert!(
        !document_is_sensitive(&mut tx, docs[2]).await?,
        "a held plain condition"
    );
    Ok(())
}

/// PRE-1.0 (C-L2, C-L1): every FHIR import stores a smoking status whose SNOMED CT answer the
/// calculators read, not only a C-CDA. Only the "implausible" text check is dropped: an answer whose
/// printed text fails another value check still waits.
#[tokio::test]
async fn a_coded_smoking_status_from_a_fhir_file_is_stored() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let smoking = |id: &str, language: &str, text: &str, day: &str| {
        json!({"resourceType": "Observation", "id": id, "status": "final", "language": language,
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "social-history"}]}],
            "code": {"coding": [{"system": "http://loinc.org", "code": "72166-2", "display": "Tobacco smoking status"}]},
            "subject": {"reference": "Patient/alex-rivera"}, "effectiveDateTime": day,
            "valueCodeableConcept": {"coding": [{"system": "http://snomed.info/sct", "code": "449868002"}], "text": text}})
    };
    let ips: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let patient = ips["entry"]
        .as_array()
        .and_then(|e| e.iter().find(|x| x["resource"]["resourceType"] == "Patient"))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("patient"))?;
    let bundle = |id: &str, r: Value| {
        serde_json::to_vec(&json!({"resourceType": "Bundle", "id": id, "type": "collection",
            "entry": [patient.clone(), {"fullUrl": format!("urn:uuid:{id}"), "resource": r}]}))
        .unwrap_or_default()
    };
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &bundle("smk", smoking("smk", "en", "Current every day smoker", "2026-03-01")),
        "smoking.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (1, 0), "{s:?}");
    assert!(items(&mut tx, doc, None).await?.is_empty());
    let stored: Vec<_> = obs(&mut tx, p)
        .await?
        .into_iter()
        .filter(|o| o.document_id == Some(doc))
        .collect();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].loinc.as_deref(), Some("72166-2"));
    // "1.200" in a Spanish resource reads two ways, on another day: that check stays
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &bundle("smk2", smoking("smk2", "es", "1.200", "2026-04-01")),
        "smoking-es.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (0, 1), "{s:?}");
    Ok(())
}

/// PRE-1.0 (CodeRabbit, mirror PR 7): a smoking status carried as a component (LOINC 72166-2 with a
/// SNOMED CT answer) is read by its own answer, as at the top level: a listed answer is stored, an
/// answer outside the list still waits.
#[tokio::test]
async fn a_coded_smoking_status_in_a_component_is_read_by_its_own_answer() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let history = |id: &str, code: &str, text: &str, day: &str| {
        json!({"resourceType": "Observation", "id": id, "status": "final",
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "social-history"}]}],
            "code": {"coding": [{"system": "http://loinc.org", "code": "29762-2", "display": "Social history"}]},
            "subject": {"reference": "Patient/alex-rivera"}, "effectiveDateTime": day,
            "component": [{
                "code": {"coding": [{"system": "http://loinc.org", "code": "72166-2", "display": "Tobacco smoking status"}]},
                "valueCodeableConcept": {"coding": [{"system": "http://snomed.info/sct", "code": code}], "text": text}}]})
    };
    let ips: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let patient = ips["entry"]
        .as_array()
        .and_then(|e| e.iter().find(|x| x["resource"]["resourceType"] == "Patient"))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("patient"))?;
    let bundle = |id: &str, r: Value| {
        serde_json::to_vec(&json!({"resourceType": "Bundle", "id": id, "type": "collection",
            "entry": [patient.clone(), {"fullUrl": format!("urn:uuid:{id}"), "resource": r}]}))
        .unwrap_or_default()
    };
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &bundle(
            "sh1",
            history("sh1", "449868002", "Current every day smoker", "2026-03-01"),
        ),
        "history.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (1, 0), "{s:?}");
    assert!(items(&mut tx, doc, None).await?.is_empty());
    let stored: Vec<_> = obs(&mut tx, p)
        .await?
        .into_iter()
        .filter(|o| o.document_id == Some(doc))
        .collect();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].loinc.as_deref(), Some("72166-2"));
    // "unknown if ever smoked" is no answer the calculators read: a person decides
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &bundle(
            "sh2",
            history("sh2", "266927001", "Unknown if ever smoked", "2026-04-01"),
        ),
        "history-unknown.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (0, 1), "{s:?}");
    Ok(())
}

/// L-FHIRLABEL: an uploaded bundle is read for security labels the way a connector pull is: a resource
/// labelled sensitive (here a CarePlan, which has no table and waits as received) makes the document
/// sensitive, so its file needs read:sensitive. The same bundle without the label is not.
#[tokio::test]
async fn an_uploaded_bundle_with_a_sensitivity_label_is_a_sensitive_document() -> R {
    use ownhealth_core::documents::document_is_sensitive;
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let bundle = |labelled: bool, id: &str| {
        let mut plan = json!({"resourceType": "CarePlan", "id": format!("plan-{id}"), "status": "active",
                              "intent": "plan", "title": "Plan de seguimiento",
                              "subject": {"reference": "Patient/alex-rivera"}});
        if labelled {
            plan["meta"] =
                json!({"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "PSY"}]});
        }
        json!({"resourceType": "Bundle", "id": format!("upload-{id}"), "type": "collection",
               "entry": [{"fullUrl": format!("urn:uuid:plan-{id}"), "resource": plan}]})
    };
    let mut docs = Vec::new();
    for (labelled, id) in [(true, "a"), (false, "b")] {
        let data = serde_json::to_vec(&bundle(labelled, id))?;
        let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "plan.json", JSON).await?;
        import_fhir(&mut tx, &env.blobs, doc).await?;
        docs.push(doc);
    }
    assert!(document_is_sensitive(&mut tx, docs[0]).await?, "the labelled bundle");
    assert!(
        !document_is_sensitive(&mut tx, docs[1]).await?,
        "the same bundle without the label"
    );
    Ok(())
}

/// U7-BUNDLELABEL: a sensitive security label on the uploaded Bundle itself makes the document
/// sensitive, though no entry carries a label of its own. The same bundle without it is not.
#[tokio::test]
async fn an_uploaded_bundle_labelled_sensitive_on_the_bundle_is_a_sensitive_document() -> R {
    use ownhealth_core::documents::document_is_sensitive;
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let bundle = |labelled: bool, id: &str| {
        let plan = json!({"resourceType": "CarePlan", "id": format!("plan-{id}"), "status": "active",
                          "intent": "plan", "title": "Plan de seguimiento",
                          "subject": {"reference": "Patient/alex-rivera"}});
        let mut b = json!({"resourceType": "Bundle", "id": format!("bundle-label-{id}"), "type": "collection",
                           "entry": [{"fullUrl": format!("urn:uuid:plan-{id}"), "resource": plan}]});
        if labelled {
            b["meta"] =
                json!({"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "PSY"}]});
        }
        b
    };
    let mut docs = Vec::new();
    for (labelled, id) in [(true, "a"), (false, "b")] {
        let data = serde_json::to_vec(&bundle(labelled, id))?;
        let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "plan.json", JSON).await?;
        import_fhir(&mut tx, &env.blobs, doc).await?;
        docs.push(doc);
    }
    assert!(
        document_is_sensitive(&mut tx, docs[0]).await?,
        "the bundle carries the label"
    );
    assert!(
        !document_is_sensitive(&mut tx, docs[1]).await?,
        "the same bundle without it"
    );
    Ok(())
}

/// A sensitive label on the Bundle covers what each entry becomes, not only the stored file: a
/// relative's condition and a held Observation with no value, both unlabelled in a Bundle labelled
/// PSY, carry `mental_health`, so the record, the review list and the counts keep them behind
/// read:sensitive.
#[tokio::test]
async fn a_sensitive_bundle_label_reaches_every_fact_and_held_resource_in_it() -> R {
    use ownhealth_ingest_structured::fhir::mapping;
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let bundle = json!({"resourceType": "Bundle", "id": "bundle-label-psy", "type": "collection",
        "meta": {"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "PSY"}]},
        "entry": [
            {"fullUrl": "urn:uuid:cond-psy", "resource": {"resourceType": "Condition", "id": "cond-psy",
             "clinicalStatus": {"coding": [{"code": "active"}]}, "code": {"text": "Ansiedad"},
             "subject": {"reference": "Patient/alex-rivera"}, "recordedDate": "2026-03-01"}},
            {"fullUrl": "urn:uuid:obs-psy", "resource": {"resourceType": "Observation", "id": "obs-psy",
             "status": "final", "code": {"text": "Escala de ansiedad"},
             "subject": {"reference": "Patient/alex-rivera"}, "effectiveDateTime": "2026-03-01"}}]});
    let data = serde_json::to_vec(&bundle)?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "psy.json", JSON).await?;
    import_fhir(&mut tx, &env.blobs, doc).await?;
    let held: Vec<Value> = sqlx::query_scalar("select payload from review_item where document_id = $1")
        .bind(doc)
        .fetch_all(&mut *tx)
        .await?;
    let raw: Vec<&Value> = held.iter().filter_map(|h| h.get("resource")).collect();
    assert_eq!(
        raw.len(),
        1,
        "the Observation with no value waits as received: {held:?}"
    );
    assert_eq!(mapping::sensitivity(raw[0]), ["mental_health"], "{held:?}");
    let conditions: Vec<Value> = records(&mut tx, "condition", p)
        .await?
        .iter()
        .map(|c| c["sensitivity"].clone())
        .chain(
            held.iter()
                .filter_map(|h| h.get("record"))
                .map(|r| r["sensitivity"].clone()),
        )
        .collect();
    assert_eq!(conditions, [json!(["mental_health"])], "{held:?}");
    Ok(())
}

/// R7-L1: a sensitive label on a Bundle makes its document sensitive even when the Bundle brings no
/// resource: no entries, entries that hold no resource, or an empty labelled Bundle line in an NDJSON
/// file. The same empty Bundle without the label is not sensitive.
#[tokio::test]
async fn a_bundle_labelled_sensitive_with_no_resource_is_a_sensitive_document() -> R {
    use ownhealth_core::documents::document_is_sensitive;
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let psy = json!({"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "PSY"}]});
    let empty = json!({"resourceType": "Bundle", "id": "bundle-empty", "type": "collection", "meta": psy,
                       "entry": []});
    let hollow = json!({"resourceType": "Bundle", "id": "bundle-hollow", "type": "collection", "meta": psy,
                        "entry": [{"fullUrl": "urn:uuid:nothing"}, {"resource": "not a resource"}]});
    let plan = json!({"resourceType": "CarePlan", "id": "plan-ndjson", "status": "active", "intent": "plan",
                      "title": "Plan de seguimiento", "subject": {"reference": "Patient/alex-rivera"}});
    let line = json!({"resourceType": "Bundle", "type": "collection", "meta": psy});
    let ndjson = format!("{plan}\n{line}\n").into_bytes();
    let unlabelled = json!({"resourceType": "Bundle", "id": "bundle-plain", "type": "collection", "entry": []});
    let mut sensitive = Vec::new();
    for (name, data, filename, mime) in [
        ("an empty Bundle", serde_json::to_vec(&empty)?, "vacio.json", JSON),
        (
            "entries with no resource",
            serde_json::to_vec(&hollow)?,
            "huecos.json",
            JSON,
        ),
        (
            "an empty Bundle line in NDJSON",
            ndjson,
            "lineas.ndjson",
            "application/fhir+ndjson",
        ),
        (
            "the empty Bundle without the label",
            serde_json::to_vec(&unlabelled)?,
            "sin.json",
            JSON,
        ),
    ] {
        let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, filename, mime).await?;
        import_fhir(&mut tx, &env.blobs, doc).await?;
        sensitive.push((name, document_is_sensitive(&mut tx, doc).await?));
    }
    assert_eq!(
        sensitive,
        [
            ("an empty Bundle", true),
            ("entries with no resource", true),
            ("an empty Bundle line in NDJSON", true),
            ("the empty Bundle without the label", false),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_holds_structured_observations_and_records() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let original = fhir_file("ips-alex.json");
    let previous = store_doc(&mut tx, &env.blobs, &fam, "alex", &original, "previous.json", JSON).await?;
    assert_eq!(import_fhir(&mut tx, &env.blobs, previous).await?.accepted, 9);
    let mut upload: Value = serde_json::from_slice(&original)?;
    upload["id"] = json!("reviewed-synthetic-ips");
    let upload = serde_json::to_vec(&upload)?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &upload, "ips.json", JSON).await?;
    ownhealth_core::documents::mark_reviewed_ingest(&mut tx, doc).await?;
    let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!(summary.accepted, 0, "{summary:?}");
    assert_eq!(summary.queued, 11, "{summary:?}");
    assert_eq!(obs(&mut tx, fam.profile("alex")).await?.len(), 3);
    assert_eq!(records(&mut tx, "condition", fam.profile("alex")).await?.len(), 1);
    let held = items(&mut tx, doc, None).await?;
    assert!(held.iter().any(|item| item.kind == "candidate_row"));
    assert!(held.iter().any(|item| item.payload["projection"] == "record"));
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_acceptance_resolves_condition_identity_and_versions() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let mut bundle: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let previous = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        bundle.to_string().as_bytes(),
        "prior.json",
        JSON,
    )
    .await?;
    import_fhir(&mut tx, &env.blobs, previous).await?;
    let original = records(&mut tx, "condition", profile).await?[0]["id"].clone();

    for (export_id, mode) in [
        ("synthetic-unchanged", "unchanged"),
        ("synthetic-changed", "changed"),
        ("synthetic-new", "new"),
    ] {
        bundle["id"] = json!(export_id);
        let condition = entries_mut(&mut bundle)
            .iter_mut()
            .find(|e| e["resource"]["id"] == "alex-rivera-htn")
            .expect("synthetic Condition");
        if mode == "changed" {
            condition["resource"]["clinicalStatus"]["coding"][0]["code"] = json!("remission");
        }
        if mode == "new" {
            condition["resource"]["id"] = json!("synthetic-new-condition");
            condition["fullUrl"] = json!("urn:uuid:synthetic-new-condition");
        }
        let doc = store_doc(
            &mut tx,
            &env.blobs,
            &fam,
            "alex",
            bundle.to_string().as_bytes(),
            "reviewed.json",
            JSON,
        )
        .await?;
        ownhealth_core::documents::mark_reviewed_ingest(&mut tx, doc).await?;
        import_fhir(&mut tx, &env.blobs, doc).await?;
        let held = items(&mut tx, doc, Some("fhir_unmapped"))
            .await?
            .into_iter()
            .find(|item| item.payload["resource_type"] == "Condition")
            .expect("reviewed Condition candidate");
        assert!(held.payload["supersedes"].is_null(), "{:?}", held.payload);
        assert!(
            !held
                .payload
                .to_string()
                .contains(original.as_str().expect("original Condition id"))
        );
        let ids = review::accept(&mut tx, held.id, fam.user("alex"), None).await?;
        let current = records(&mut tx, "condition", profile).await?;
        match mode {
            "unchanged" => {
                assert_eq!(
                    current.len(),
                    1,
                    "accepting unchanged FHIR must not duplicate a current Condition"
                );
                assert_eq!(current[0]["id"], original);
                assert!(ids.is_empty());
            }
            "changed" => {
                assert_eq!(current.len(), 1);
                assert_eq!(current[0]["id"], json!(ids[0]));
                assert_eq!(current[0]["clinical_status"], "remission");
                assert_eq!(current[0]["supersedes"], original);
            }
            "new" => {
                assert_eq!(current.len(), 2);
                let new = current
                    .iter()
                    .find(|row| row["id"] == json!(ids[0]))
                    .expect("new current Condition");
                assert!(new["supersedes"].is_null());
            }
            _ => unreachable!(),
        }
    }
    Ok(())
}

async fn reviewed_fhir_projection_versions(table: &str, resource: Value, changed: Value) -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let fixture: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let patient = fixture["entry"]
        .as_array()
        .expect("fixture entries")
        .iter()
        .find(|e| e["resource"]["resourceType"] == "Patient")
        .expect("synthetic Patient");
    let rows = resource["component"].as_array().map_or(1, Vec::len);
    // an observation keeps the resource as sent in source_fhir; its fhir is built from the row
    let sent = if table == "observation" {
        "coalesce(f.source_fhir, f.fhir)"
    } else {
        "f.fhir"
    };
    let current_sql = format!(
        "select f.id, f.supersedes, {sent} from {table} f join src s on f.src_id = s.id
         where f.status = 'current' order by s.import_ref, f.id"
    );
    let mut new = changed.clone();
    new["id"] = json!("synthetic-new-resource");
    let mut original = Vec::new();
    let mut corrections = Vec::new();
    for (mode, resource) in [
        ("prior", &resource),
        ("unchanged", &resource),
        ("changed", &changed),
        ("new", &new),
    ] {
        let bundle = json!({
            "resourceType": "Bundle", "id": mode, "type": "collection",
            "entry": [patient, {"resource": resource}],
        });
        let doc = store_doc(
            &mut tx,
            &env.blobs,
            &fam,
            "alex",
            &serde_json::to_vec(&bundle)?,
            "synthetic.json",
            JSON,
        )
        .await?;
        if mode == "prior" {
            assert_eq!(import_fhir(&mut tx, &env.blobs, doc).await?.accepted, rows as i64);
            original = sqlx::query_as::<_, (Uuid, Option<Uuid>, Value)>(sqlx::AssertSqlSafe(current_sql.as_str()))
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .map(|(id, _, _)| id)
                .collect();
            continue;
        }
        ownhealth_core::documents::mark_reviewed_ingest(&mut tx, doc).await?;
        let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
        assert_eq!((summary.accepted, summary.queued), (0, rows as i64));
        let mut items = items(&mut tx, doc, None).await?;
        items.sort_by_key(|item| {
            item.payload["src"]["import_ref"]
                .as_str()
                .expect("FHIR import reference")
                .to_owned()
        });
        assert_eq!(items.len(), rows);
        let mut result = Vec::new();
        for item in items {
            assert!(item.payload["supersedes"].is_null());
            result.extend(review::accept(&mut tx, item.id, fam.user("alex"), None).await?);
        }
        let current = sqlx::query_as::<_, (Uuid, Option<Uuid>, Value)>(sqlx::AssertSqlSafe(current_sql.as_str()))
            .fetch_all(&mut *tx)
            .await?;
        match mode {
            "unchanged" => {
                assert!(result.is_empty(), "{table}: an unchanged resource creates no facts");
                assert_eq!(current.iter().map(|(id, _, _)| *id).collect::<Vec<_>>(), original);
            }
            "changed" => {
                assert_eq!(result.len(), rows);
                assert_eq!(current.len(), rows);
                for (i, (id, old, fhir)) in current.iter().enumerate() {
                    assert_eq!((*id, *old, fhir), (result[i], Some(original[i]), resource));
                }
                corrections = result;
            }
            "new" => {
                assert_eq!(result.len(), rows);
                assert_eq!(current.len(), rows * 2);
                for (id, old, fhir) in &current {
                    if result.contains(id) {
                        assert_eq!((*old, fhir), (None, resource));
                    } else {
                        assert!(corrections.contains(id));
                    }
                }
            }
            _ => unreachable!(),
        }
    }
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_observation_acceptance_resolves_component_versions() -> R {
    let bundle: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let bp = bundle["entry"]
        .as_array()
        .expect("fixture entries")
        .iter()
        .find(|e| e["resource"]["id"] == "alex-bp-1")
        .expect("synthetic blood pressure Observation")["resource"]
        .clone();
    let mut changed = bp.clone();
    changed["component"][0]["valueQuantity"]["value"] = json!(123);
    reviewed_fhir_projection_versions("observation", bp, changed).await
}

#[tokio::test]
async fn reviewed_fhir_family_acceptance_resolves_member_versions() -> R {
    let member = json!({
        "resourceType": "FamilyMemberHistory", "id": "synthetic-mother", "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MTH"}]},
        "bornDate": "1962",
    });
    let mut changed = member.clone();
    changed["bornDate"] = json!("1963");
    reviewed_fhir_projection_versions("family_member", member, changed).await
}

fn ips_resource(id: &str) -> anyhow::Result<Value> {
    let bundle: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let entry = bundle["entry"]
        .as_array()
        .expect("fixture entries")
        .iter()
        .find(|entry| entry["resource"]["id"] == id)
        .expect("synthetic resource");
    Ok(entry["resource"].clone())
}

async fn hold_reviewed_resource(
    conn: &mut PgConnection,
    env: &Env,
    fam: &ownhealth_core::demo::Family,
    export: &str,
    issuer: &str,
    resource: &Value,
) -> anyhow::Result<ReviewItem> {
    let mut patient = ips_resource("alex-rivera")?;
    patient["identifier"] = json!([{"system": issuer, "value": "synthetic-alex"}]);
    let bundle = json!({
        "resourceType": "Bundle", "id": export, "type": "collection",
        "entry": [{"resource": patient}, {"resource": resource}],
    });
    let doc = store_doc(
        conn,
        &env.blobs,
        fam,
        "alex",
        &serde_json::to_vec(&bundle)?,
        "synthetic.json",
        JSON,
    )
    .await?;
    ownhealth_core::documents::mark_reviewed_ingest(conn, doc).await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    let held = items(conn, doc, None).await?;
    let [item] = held.as_slice() else {
        panic!("expected one held resource");
    };
    Ok(item.clone())
}

/// The labels of the only current record of `kind` after a labelled resource and then an update of it are approved.
async fn labels_after_update(
    kind: &str,
    resource: &Value,
    update: &Value,
    edits: Option<&Value>,
) -> anyhow::Result<Value> {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let issuer = "https://records.example";
    let first = hold_reviewed_resource(&mut tx, &env, &fam, "label-first", issuer, resource).await?;
    let old = review::accept(&mut tx, first.id, fam.user("alex"), None).await?;
    let before = records(&mut tx, kind, fam.profile("alex")).await?;
    assert_eq!(before.len(), 1, "{kind}");
    assert_eq!(before[0]["sensitivity"], json!(["mental_health"]), "{kind}");
    let second = hold_reviewed_resource(&mut tx, &env, &fam, "label-second", issuer, update).await?;
    let new = review::accept(&mut tx, second.id, fam.user("alex"), edits).await?;
    let after = records(&mut tx, kind, fam.profile("alex")).await?;
    assert_eq!(after.len(), 1, "{kind}");
    assert_eq!(after[0]["id"], json!(new[0]), "{kind}");
    assert_eq!(after[0]["supersedes"], json!(old[0]), "{kind}");
    Ok(after[0]["sensitivity"].clone())
}

fn labelled(mut resource: Value, code: &str) -> Value {
    resource["meta"] =
        json!({"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": code}]});
    resource
}

/// A source mostly sends an update without the sensitive label of the earlier version (#639).
#[tokio::test]
async fn an_update_from_the_source_keeps_the_label_of_a_record() -> R {
    let mut medicine = ips_resource("alex-rivera-enalapril")?;
    medicine
        .as_object_mut()
        .expect("synthetic medicine")
        .shift_remove("medicationReference");
    medicine["medicationCodeableConcept"] = json!({"text": "Enalapril 10 mg"});
    let mut lost = Vec::new();
    for (kind, resource, field, value) in [
        (
            "condition",
            ips_resource("alex-rivera-htn")?,
            "/clinicalStatus/coding/0/code",
            "remission",
        ),
        ("medication", medicine, "/dosage/0/text", "20 mg once a day"),
        ("allergy", ips_resource("alex-rivera-pen")?, "/criticality", "low"),
        (
            "immunization",
            ips_resource("alex-rivera-flu-2025")?,
            "/lotNumber",
            "SYN-0426",
        ),
        (
            "procedure",
            ips_resource("alex-rivera-cataract")?,
            "/performedDateTime",
            "2022-09-13",
        ),
        (
            "visit",
            ips_resource("alex-enc-1")?,
            "/period/start",
            "2026-05-12T09:30:00+02:00",
        ),
    ] {
        let mut update = resource.clone();
        *update.pointer_mut(field).expect("a field of the resource") = json!(value);
        let labels = labels_after_update(kind, &labelled(resource, "PSY"), &update, None).await?;
        if labels != json!(["mental_health"]) {
            lost.push(format!("{kind}: {labels}"));
        }
    }
    assert!(lost.is_empty(), "the update took the label off: {lost:#?}");
    Ok(())
}

/// The same for a relative: the labels of the earlier version stay, and the update adds its own (#639).
#[tokio::test]
async fn an_update_from_the_source_keeps_the_label_of_a_relative() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let issuer = "https://records.example";
    let relative = |born: &str| {
        json!({
            "resourceType": "FamilyMemberHistory", "id": "synthetic-mother", "status": "completed",
            "patient": {"reference": "Patient/alex-rivera"},
            "relationship": {"coding": [
                {"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MTH"}]},
            "bornDate": born,
        })
    };
    let mut stored = Vec::new();
    for (export, resource) in [
        ("label-first", labelled(relative("1962"), "PSY")),
        ("label-second", relative("1963")),
        ("label-third", labelled(relative("1964"), "STD")),
    ] {
        let item = hold_reviewed_resource(&mut tx, &env, &fam, export, issuer, &resource).await?;
        let id = review::accept(&mut tx, item.id, fam.user("alex"), None).await?[0];
        let row: (Option<Uuid>, Vec<String>) =
            sqlx::query_as("select supersedes, sensitivity from family_member where id = $1 and status = 'current'")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        stored.push((id, row));
    }
    let [(first, (none, a)), (second, (b_old, b)), (_, (c_old, c))] = stored.as_slice() else {
        panic!("three versions");
    };
    assert_eq!((*none, *b_old, *c_old), (None, Some(*first), Some(*second)));
    assert_eq!(*a, ["mental_health"]);
    assert_eq!(*b, ["mental_health"], "the update took the label off");
    assert_eq!(*c, ["mental_health", "sexual_health"]);
    Ok(())
}

/// The update brings a label of its own, which joins that of the record. A reviewer's edit can take the new label off,
/// but not the one of the stored record: only a correction does that.
#[tokio::test]
async fn an_update_from_the_source_adds_its_label_to_those_of_the_record() -> R {
    let resource = ips_resource("alex-rivera-htn")?;
    let mut update = resource.clone();
    update["clinicalStatus"]["coding"][0]["code"] = json!("remission");
    let update = labelled(update, "STD");
    let resource = labelled(resource, "PSY");
    let labels = labels_after_update("condition", &resource, &update, None).await?;
    assert_eq!(labels, json!(["mental_health", "sexual_health"]));
    let edits = json!({"sensitivity": []});
    let labels = labels_after_update("condition", &resource, &update, Some(&edits)).await?;
    assert_eq!(labels, json!(["mental_health"]), "the label of the stored record");
    Ok(())
}

/// A bundle of one card or file from `issuer`: Alex's patient record and `resources`.
async fn issued_bundle(
    conn: &mut PgConnection,
    fam: &ownhealth_core::demo::Family,
    issuer: &str,
    resources: &[&Value],
) -> anyhow::Result<Value> {
    let alex = ownhealth_core::access::get_profile(conn, fam.profile("alex"))
        .await?
        .expect("Alex");
    let mut entries = vec![json!({"resource": {
        "resourceType": "Patient", "id": "alex-rivera", "name": [{"text": alex.display_name}],
        "birthDate": alex.birth_date, "identifier": [{"system": issuer, "value": "synthetic-alex"}]
    }})];
    entries.extend(resources.iter().map(|resource| json!({"resource": resource})));
    Ok(json!({"resourceType": "Bundle", "type": "collection", "entry": entries}))
}

/// Import one card of a SMART Health Card file: each card is a bundle of the same document.
async fn import_card(
    conn: &mut PgConnection,
    fam: &ownhealth_core::demo::Family,
    doc: Uuid,
    card: &str,
    bundle: &Value,
) -> anyhow::Result<ownhealth_core::ingest::ImportSummary> {
    let profile = ownhealth_core::access::get_profile(&mut *conn, fam.profile("alex"))
        .await?
        .expect("Alex");
    let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(bundle)?, false)?;
    let (summary, _) =
        ownhealth_ingest_structured::fhir::import_read(conn, &file, &profile, doc, card, "SMART Health Card").await?;
    Ok(summary)
}

fn shared_card_relative(died: &str) -> Value {
    json!({
        "resourceType": "FamilyMemberHistory", "id": "synthetic-card-relative", "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"}, "deceasedDate": died,
        "relationship": {"coding": [{"system": ownhealth_core::family::ROLE_CODE, "code": "GGRFTH"}]},
        "meta": {"tag": [{"system": ownhealth_core::family::ancestors::FHIR_TAG, "code": "shared"}]}
    })
}

/// A relative tagged as shared in the file is approved as the profile's own relative, and a later
/// reviewed copy with the birth year corrected replaces it there and drops a death age the new
/// dates no longer allow.
#[tokio::test]
async fn a_reviewed_birth_year_correction_drops_an_incompatible_inherited_death_age() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let issuer = "urn:synthetic-fern-register";
    let resource = json!({
        "resourceType": "FamilyMemberHistory", "id": "synthetic-age-correction", "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": ownhealth_core::family::ROLE_CODE, "code": "GGRFTH"}]},
        "bornDate":"1900-01-01", "deceasedDate": "1980-01-01",
        "meta": {"tag": [{"system": ownhealth_core::family::ancestors::FHIR_TAG, "code": "shared"}]}
    });
    let actor = fam.user("alex");
    let original = hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-age-first", issuer, &resource).await?;
    let first = review::accept(&mut tx, original.id, actor, None).await?;
    let [local] = first.as_slice() else {
        anyhow::bail!("expected one relative, got {first:?}");
    };
    let row = ownhealth_core::family::get(&mut tx, *local)
        .await?
        .expect("the relative");
    assert_eq!(row.death_age, Some(80));
    assert!(row.ancestor_id.is_none(), "an imported relative stays on the profile");

    let update = hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-age-next", issuer, &resource).await?;
    let edits = json!({"born_year":1901});
    let next = review::accept(&mut tx, update.id, actor, Some(&edits)).await?;
    let [replacement] = next.as_slice() else {
        anyhow::bail!("expected one relative, got {next:?}");
    };
    let corrected = ownhealth_core::family::get(&mut tx, *replacement)
        .await?
        .expect("the corrected relative");
    assert_eq!(corrected.born_date.as_deref(), Some("1901"));
    assert_eq!(corrected.death_age, None);
    assert!(corrected.ancestor_id.is_none());
    let old = ownhealth_core::family::get(&mut tx, *local)
        .await?
        .expect("the first relative");
    assert_eq!(old.status, "superseded", "the correction replaced the first relative");
    let shared: i64 = sqlx::query_scalar("select count(*) from family_ancestor")
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(shared, 0);
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_reexport_preserves_observation_correction() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let issuer = "urn:labnorte";
    let received = ips_resource("alex-rivera-hba1c")?;
    let first = hold_reviewed_resource(&mut tx, &env, &fam, "first", issuer, &received).await?;
    let fixed = review::accept(&mut tx, first.id, reviewer, Some(&json!({"value_num": "5.1"}))).await?[0];
    let projected: Value = sqlx::query_scalar("select fhir from observation where id = $1")
        .bind(fixed)
        .fetch_one(&mut *tx)
        .await?;
    assert_ne!(projected["valueQuantity"]["value"], received["valueQuantity"]["value"]);
    assert_eq!(projected["valueQuantity"]["value"].as_f64(), Some(5.1));

    let again = hold_reviewed_resource(&mut tx, &env, &fam, "reexport", issuer, &received).await?;
    let result = review::accept(&mut tx, again.id, reviewer, None).await?;
    assert!(
        result.is_empty(),
        "unchanged received FHIR replaced a review correction"
    );
    let status: String = sqlx::query_scalar("select status from observation where id = $1")
        .bind(fixed)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(status, "current");

    let mut changed = received;
    changed["valueQuantity"]["value"] = json!(6.1);
    let update = hold_reviewed_resource(&mut tx, &env, &fam, "changed-export", issuer, &changed).await?;
    let newer = review::accept(&mut tx, update.id, reviewer, None).await?[0];
    let (parent, sent, fhir): (Uuid, Value, Value) =
        sqlx::query_as("select supersedes, source_fhir, fhir from observation where id = $1")
            .bind(newer)
            .fetch_one(&mut *tx)
            .await?;
    // the resource as sent is kept; the stored one is built from the new row
    assert_eq!((parent, &sent), (fixed, &changed));
    assert_eq!(fhir["valueQuantity"]["value"].as_f64(), Some(6.1));
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_cross_issuer_copy_does_not_shadow_update() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let resource = ips_resource("alex-rivera-hba1c")?;
    let first = hold_reviewed_resource(&mut tx, &env, &fam, "a-first", "urn:labnorte", &resource).await?;
    let a = review::accept(&mut tx, first.id, reviewer, None).await?[0];

    let mut changed = resource;
    changed["valueQuantity"]["value"] = json!(6.1);
    let copy = hold_reviewed_resource(&mut tx, &env, &fam, "b-first", "urn:synthetic-lab-b", &changed).await?;
    let b = review::accept(&mut tx, copy.id, reviewer, None).await?[0];

    let update = hold_reviewed_resource(&mut tx, &env, &fam, "a-update", "urn:labnorte", &changed).await?;
    let result = review::accept(&mut tx, update.id, reviewer, None).await?;
    assert_eq!(
        result.len(),
        1,
        "identical FHIR from issuer B shadowed issuer A's update"
    );
    let parent: Uuid = sqlx::query_scalar("select supersedes from observation where id = $1")
        .bind(result[0])
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(parent, a);
    let status: String = sqlx::query_scalar("select status from observation where id = $1")
        .bind(b)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(status, "current");
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_observation_update_keeps_received_lifecycle() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut resource = ips_resource("alex-rivera-hba1c")?;
    let mut previous = None;
    for (export, source_status, value, expected) in [
        ("initial", "preliminary", 5.2, "provisional"),
        ("interim", "preliminary", 5.4, "provisional"),
        ("final", "final", 5.6, "current"),
    ] {
        resource["status"] = json!(source_status);
        resource["valueQuantity"]["value"] = json!(value);
        let item = hold_reviewed_resource(&mut tx, &env, &fam, export, "urn:labnorte", &resource).await?;
        let id = review::accept(&mut tx, item.id, fam.user("alex"), None).await?[0];
        let (status, parent): (String, Option<Uuid>) =
            sqlx::query_as("select status, supersedes from observation where id = $1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(status, expected, "{export}: lifecycle must follow the received status");
        assert_eq!(parent, previous);
        if let Some(old) = previous {
            let status: String = sqlx::query_scalar("select status from observation where id = $1")
                .bind(old)
                .fetch_one(&mut *tx)
                .await?;
            assert_eq!(status, "superseded");
        }
        previous = Some(id);
    }
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_family_no_op_edits_keep_received_resource() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    for (id, edits) in [("empty", json!({})), ("same-field", json!({"born_year": 1962}))] {
        let received = json!({
            "resourceType": "FamilyMemberHistory", "id": id, "status": "completed",
            "patient": {"reference": "Patient/alex-rivera"},
            "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MTH"}]},
            "bornDate": "1962",
        });
        let item = hold_reviewed_resource(&mut tx, &env, &fam, id, "urn:labnorte", &received).await?;
        assert_eq!(item.payload["member"]["born_year"], 1962);
        let created = review::accept(&mut tx, item.id, fam.user("alex"), Some(&edits)).await?[0];
        let fhir: Value = sqlx::query_scalar("select fhir from family_member where id = $1")
            .bind(created)
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(fhir, received, "{id}: a no-op edit replaced the received family FHIR");
        let item = hold_reviewed_resource(
            &mut tx,
            &env,
            &fam,
            &format!("reexport-{id}"),
            "urn:labnorte",
            &received,
        )
        .await?;
        assert!(
            review::accept(&mut tx, item.id, fam.user("alex"), None)
                .await?
                .is_empty()
        );
    }
    Ok(())
}

#[tokio::test]
async fn another_issuers_identical_copy_does_not_hide_an_update() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let mut data: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let d1 = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        data.to_string().as_bytes(),
        "a.json",
        JSON,
    )
    .await?;
    import_fhir(&mut tx, &env.blobs, d1).await?;
    let old_id: Uuid = sqlx::query_scalar("select id from observation where profile_id = $1 and loinc = '4548-4'")
        .bind(p)
        .fetch_one(&mut *tx)
        .await?;
    correct_a1c(&mut data);
    let updated = data["entry"]
        .as_array()
        .expect("fixture entries")
        .iter()
        .find(|e| e["resource"]["id"] == "alex-rivera-hba1c")
        .expect("synthetic A1c")["resource"]
        .clone();
    // another lab's file already carries the exact updated resource, under the same id
    let other = json!({"resourceType": "Bundle", "id": "other-lab-1", "type": "collection",
        "entry": [{"resource": updated}]});
    let d_other = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        other.to_string().as_bytes(),
        "o.json",
        JSON,
    )
    .await?;
    import_fhir(&mut tx, &env.blobs, d_other).await?;
    for item in items(&mut tx, d_other, None).await? {
        review::accept(&mut tx, item.id, fam.user("alex"), None).await?;
    }
    assert!(
        a1c_values(&mut tx, p)
            .await?
            .contains(&("6.4".to_string(), "current".to_string()))
    );
    let doc2 = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        data.to_string().as_bytes(),
        "b.json",
        JSON,
    )
    .await?;
    import_fhir(&mut tx, &env.blobs, doc2).await?;
    let held: Vec<ReviewItem> = items(&mut tx, doc2, Some("candidate_row"))
        .await?
        .into_iter()
        .filter(|i| i.reasons.iter().any(|r| r == "conflict"))
        .collect();
    assert_eq!(
        held.len(),
        1,
        "the first issuer's update was skipped as another issuer's duplicate"
    );
    assert_eq!(held[0].payload["supersedes"], json!(old_id.to_string()));
    Ok(())
}

#[tokio::test]
async fn reviewer_edits_never_replace_the_received_resource() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let forged = json!({"fhir": {"resourceType": "Condition", "id": "synthetic-forged"}});
    let condition = ips_resource("alex-rivera-htn")?;
    let item = hold_reviewed_resource(&mut tx, &env, &fam, "cond", "urn:labnorte", &condition).await?;
    let created = review::accept(&mut tx, item.id, reviewer, Some(&forged)).await?[0];
    let fhir: Value = sqlx::query_scalar("select fhir from condition where id = $1")
        .bind(created)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(fhir, condition, "an edit replaced the received condition resource");
    let again = hold_reviewed_resource(&mut tx, &env, &fam, "cond-again", "urn:labnorte", &condition).await?;
    assert!(review::accept(&mut tx, again.id, reviewer, None).await?.is_empty());

    let member = json!({
        "resourceType": "FamilyMemberHistory", "id": "synthetic-mother", "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MTH"}]},
        "bornDate": "1962",
    });
    let item = hold_reviewed_resource(&mut tx, &env, &fam, "member", "urn:labnorte", &member).await?;
    let edits = json!({"fhir": {"resourceType": "FamilyMemberHistory"}});
    let created = review::accept(&mut tx, item.id, reviewer, Some(&edits)).await?[0];
    let fhir: Value = sqlx::query_scalar("select fhir from family_member where id = $1")
        .bind(created)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(fhir, member, "an edit replaced the received family resource");
    let again = hold_reviewed_resource(&mut tx, &env, &fam, "member-again", "urn:labnorte", &member).await?;
    assert!(review::accept(&mut tx, again.id, reviewer, None).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn family_review_edits_drop_impossible_or_living_inherited_death_age() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");

    let member = json!({
        "resourceType": "FamilyMemberHistory",
        "id": "synthetic-ancestor-age-bound",
        "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "GGRFTH"}]},
        "bornDate": "1900-01-01",
        "deceasedDate": "1980-01-01",
    });
    let item = hold_reviewed_resource(&mut tx, &env, &fam, "age-bound", "urn:labnorte", &member).await?;
    let edits = json!({"born_year": 2000, "death_date": null});
    let created = review::accept(&mut tx, item.id, reviewer, Some(&edits)).await?[0];
    let (born_year, death_date, death_age, deceased): (Option<i32>, Option<String>, Option<i32>, bool) =
        sqlx::query_as("select born_year, death_date, death_age, deceased from family_member where id = $1")
            .bind(created)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(born_year, Some(2000));
    assert_eq!(death_date, None);
    assert_eq!(death_age, None);
    assert!(deceased);

    let unshared = json!({
        "resourceType": "FamilyMemberHistory",
        "id": "synthetic-relative-living",
        "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "FTH"}]},
        "bornDate": "1900-01-01",
        "deceasedDate": "1980-01-01",
    });
    let item = hold_reviewed_resource(&mut tx, &env, &fam, "living", "urn:labnorte", &unshared).await?;
    let edits = json!({"deceased": false, "death_date": null});
    let created = review::accept(&mut tx, item.id, reviewer, Some(&edits)).await?[0];
    let (death_date, death_age, deceased): (Option<String>, Option<i32>, bool) =
        sqlx::query_as("select death_date, death_age, deceased from family_member where id = $1")
            .bind(created)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(death_date, None);
    assert_eq!(death_age, None);
    assert!(!deceased);
    Ok(())
}

#[tokio::test]
async fn fhir_age_only_import_marked_living_drops_death_age() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");

    let age_only = json!({
        "resourceType": "FamilyMemberHistory",
        "id": "synthetic-relative-age-only",
        "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "FTH"}]},
        "bornDate": "1920-01-01",
        "deceasedAge": {"value": 80, "unit": "yr", "system": "http://unitsofmeasure.org", "code": "a"},
    });
    let item = hold_reviewed_resource(&mut tx, &env, &fam, "age-only", "urn:labnorte", &age_only).await?;
    let edits = json!({"deceased": false});
    let created = review::accept(&mut tx, item.id, reviewer, Some(&edits)).await?[0];
    let (death_date, death_age, deceased): (Option<String>, Option<i32>, bool) =
        sqlx::query_as("select death_date, death_age, deceased from family_member where id = $1")
            .bind(created)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(death_date, None);
    assert_eq!(death_age, None);
    assert!(!deceased);
    Ok(())
}

#[tokio::test]
async fn held_fhir_family_item_with_impossible_death_age_is_rejected_when_only_notes_edited() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let profile = fam.profile("alex");

    let item_id = review::create_item(
        &mut tx,
        &review::ReviewItemIn {
            kind: "fhir_unmapped".into(),
            household_id: Some(fam.household_id),
            profile_id: Some(profile),
            payload: json!({
                "projection": "family_member",
                "member": {
                    "profile_id": profile,
                    "relationship": "GGRFTH",
                    "born_date": "2000",
                    "born_year": 2000,
                    "death_age": 80,
                    "deceased": true,
                    "fhir": {
                        "resourceType": "FamilyMemberHistory",
                        "id": "synthetic-held-impossible-age",
                        "status": "completed",
                        "patient": {"reference": "Patient/alex-rivera"},
                        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "GGRFTH"}]},
                        "bornDate": "2000",
                        "deceasedAge": {"value": 80, "unit": "yr", "system": "http://unitsofmeasure.org", "code": "a"}
                    }
                },
                "src": {
                    "profile_id": profile,
                    "kind": "fhir_import",
                    "actor_kind": "user",
                    "actor_id": reviewer,
                    "label": "Synthetic FHIR import",
                    "import_ref": "urn:labnorte/FamilyMemberHistory/synthetic-held-impossible-age"
                },
                "resource_type": "FamilyMemberHistory",
                "vital_dates": true,
            }),
            ..review::ReviewItemIn::default()
        },
    )
    .await?;

    let edits = json!({"notes": "Reviewed"});
    let err = review::accept(&mut tx, item_id, reviewer, Some(&edits))
        .await
        .expect_err("held FHIR item with bornDate 2000 and death_age 80 must be rejected");
    assert!(matches!(err, ownhealth_core::Error::Invalid(_)), "{err:?}");
    Ok(())
}

#[tokio::test]
async fn fractional_fhir_death_age_within_elapsed_years_maps_to_family_projection() -> R {
    use chrono::{Datelike, NaiveDate, Utc};

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");

    // Pick a birth date 16 years and ~6 months before today so completed years since birth is 16:
    // 16.5 years is plausible, whereas rounding to 17 would exceed the elapsed-age bound.
    let today = Utc::now().date_naive();
    let born = NaiveDate::from_ymd_opt(today.year() - 16, 1, 1)
        .filter(|d| today.years_since(*d) == Some(16))
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(today.year() - 17, 7, 1).expect("valid fallback date"));
    assert_eq!(today.years_since(born), Some(16));

    let fractional = json!({
        "resourceType": "FamilyMemberHistory",
        "id": "synthetic-relative-fractional-age",
        "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "SIB"}]},
        "bornDate": born.format("%Y-%m-%d").to_string(),
        "deceasedAge": {"value": 16.5, "unit": "yr", "system": "http://unitsofmeasure.org", "code": "a"},
    });
    let item = hold_reviewed_resource(&mut tx, &env, &fam, "fractional-age", "urn:labnorte", &fractional).await?;
    assert_eq!(
        item.payload.get("projection").and_then(Value::as_str),
        Some("family_member"),
        "plausible fractional age must keep an editable family_member projection: {:?}",
        item.payload
    );
    assert_eq!(item.payload["member"]["death_age"], json!(16));

    let created = review::accept(&mut tx, item.id, reviewer, None).await?[0];
    let (death_age, deceased): (Option<i32>, bool) =
        sqlx::query_as("select death_age, deceased from family_member where id = $1")
            .bind(created)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(death_age, Some(16));
    assert!(deceased);
    Ok(())
}

#[tokio::test]
async fn held_fhir_tagged_relative_normalizes_deceased_and_stays_local_on_notes_edit() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let profile = fam.profile("alex");

    // `deceased` starts false while `death_age` is set, and the resource carries the shared tag:
    // approval stores a deceased relative on the profile, never a shared one.
    let item_id = review::create_item(
        &mut tx,
        &review::ReviewItemIn {
            kind: "fhir_unmapped".into(),
            household_id: Some(fam.household_id),
            profile_id: Some(profile),
            payload: json!({
                "projection": "family_member",
                "member": {
                    "profile_id": profile,
                    "relationship": "FTH",
                    "born_date": "1920-01-01",
                    "born_year": 1920,
                    "death_age": 80,
                    "deceased": false,
                    "fhir": {
                        "resourceType": "FamilyMemberHistory",
                        "id": "synthetic-held-shared-normalize",
                        "meta": {"tag": [{"system": "urn:ownhealth:shared-ancestor", "code": "shared"}]},
                        "status": "completed",
                        "patient": {"reference": "Patient/alex-rivera"},
                        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "FTH"}]},
                        "bornDate": "1920-01-01",
                        "deceasedAge": {"value": 80, "unit": "yr", "system": "http://unitsofmeasure.org", "code": "a"}
                    }
                },
                "src": {
                    "profile_id": profile,
                    "kind": "fhir_import",
                    "actor_kind": "user",
                    "actor_id": reviewer,
                    "label": "Synthetic FHIR import",
                    "import_ref": "urn:labnorte/FamilyMemberHistory/synthetic-held-shared-normalize"
                },
                "resource_type": "FamilyMemberHistory",
            }),
            ..review::ReviewItemIn::default()
        },
    )
    .await?;

    let edits = json!({"notes": "Reviewed"});
    let created = review::accept(&mut tx, item_id, reviewer, Some(&edits)).await?[0];
    let (ancestor_id, deceased): (Option<Uuid>, bool) =
        sqlx::query_as("select ancestor_id, deceased from family_member where id = $1")
            .bind(created)
            .fetch_one(&mut *tx)
            .await?;
    assert!(deceased);
    assert!(ancestor_id.is_none(), "an imported relative stays on the profile");
    Ok(())
}

/// A file imported earlier whose only stored reference is a resource held without a
/// projection (its review item stores `src.import_ref` alone, with no `src.kind`) keeps its
/// document's issuer, so the same resource from the same issuer in another file is the item already
/// open.
#[tokio::test]
async fn a_legacy_file_cited_only_by_an_unprojected_item_keeps_its_issuer() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let bundle = issued_bundle(
        &mut tx,
        &fam,
        "urn:synthetic-plan-issuer",
        &[
            &json!({"resourceType": "CarePlan", "id": "synthetic-plan", "status": "active", "intent": "plan",
                  "subject": {"reference": "Patient/alex-rivera"}}),
        ],
    )
    .await?;
    let bytes = serde_json::to_vec(&bundle)?;
    let first = store_doc(&mut tx, &env.blobs, &fam, "alex", &bytes, "plan.json", JSON).await?;
    let summary = import_fhir(&mut tx, &env.blobs, first).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    let held = items(&mut tx, first, Some("fhir_unmapped")).await?;
    assert_eq!(held.len(), 1);
    assert!(held[0].payload["src"].get("kind").is_none(), "{}", held[0].payload);
    tx.commit().await?;

    let mut tx = env.tx().await?;
    let mut again = bundle.clone();
    again["id"] = json!("synthetic-plan-reissued");
    let second = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &serde_json::to_vec(&again)?,
        "plan-again.json",
        JSON,
    )
    .await?;
    let repeat = import_fhir(&mut tx, &env.blobs, second).await?;
    assert_eq!(
        (repeat.queued, repeat.skipped),
        (0, 1),
        "the same issuer's resource was queued twice: {repeat:?}"
    );
    Ok(())
}

/// Import `bundle` as a new file of Alex's, under `name`.
async fn import_file(
    conn: &mut PgConnection,
    env: &Env,
    fam: &ownhealth_core::demo::Family,
    bundle: &Value,
    name: &str,
) -> anyhow::Result<(Uuid, ownhealth_core::ingest::ImportSummary)> {
    let doc = store_doc(conn, &env.blobs, fam, "alex", &serde_json::to_vec(bundle)?, name, JSON).await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

/// What each open review item of `doc` would replace (null for none).
async fn supersedes(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select coalesce(payload->'supersedes', 'null') from review_item
             where document_id = $1 and status = 'open'",
    )
    .bind(doc)
    .fetch_all(conn)
    .await?)
}

/// A relative with no shared tag.
fn legacy_relative(died: &str) -> Value {
    let mut relative = shared_card_relative(died);
    relative.as_object_mut().expect("the relative").shift_remove("meta");
    relative["id"] = json!("synthetic-legacy-relative");
    relative
}

/// A FHIR file keeps the issuer its document recorded: a new file from the same issuer with the same observation and relative is
/// a duplicate, and one that changed them names the versions it would replace.
#[tokio::test]
async fn a_legacy_file_keeps_its_issuer_for_its_observations_and_relatives() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let issuer = "urn:synthetic-legacy-file";
    let a1c = ips_resource("alex-rivera-hba1c")?;
    let mut bundle = issued_bundle(&mut tx, &fam, issuer, &[&a1c, &legacy_relative("1951")]).await?;
    bundle["id"] = json!("synthetic-legacy-file");
    let (_, summary) = import_file(&mut tx, &env, &fam, &bundle, "legacy.json").await?;
    assert_eq!((summary.accepted, summary.queued), (2, 0), "{summary:?}");
    let a1c_id: Uuid = sqlx::query_scalar("select id from observation where profile_id = $1 and loinc = '4548-4'")
        .bind(alex)
        .fetch_one(&mut *tx)
        .await?;
    let link = ownhealth_core::family::list(&mut tx, alex, true)
        .await?
        .pop()
        .expect("the relative");
    tx.commit().await?;

    let mut tx = env.tx().await?;
    let mut again = bundle.clone();
    again["id"] = json!("synthetic-legacy-file-again");
    let (_, repeat) = import_file(&mut tx, &env, &fam, &again, "again.json").await?;
    assert_eq!(
        (repeat.accepted, repeat.queued, repeat.reasons.get("duplicate").copied()),
        (0, 0, Some(2)),
        "the same issuer's unchanged file was not a duplicate: {repeat:?}"
    );

    let mut a1c = a1c.clone();
    a1c["valueQuantity"]["value"] = json!(6.4);
    let mut changed = issued_bundle(&mut tx, &fam, issuer, &[&a1c, &legacy_relative("1960")]).await?;
    changed["id"] = json!("synthetic-legacy-file-changed");
    let (later, summary) = import_file(&mut tx, &env, &fam, &changed, "changed.json").await?;
    assert_eq!((summary.accepted, summary.queued), (0, 2), "{summary:?}");
    let mut targets = supersedes(&mut tx, later).await?;
    targets.sort_by_key(Value::to_string);
    let mut expected = vec![json!(a1c_id), json!(link.id)];
    expected.sort_by_key(Value::to_string);
    assert_eq!(targets, expected, "a change from the same issuer lost its target");
    Ok(())
}

/// Released importers stored each component of an Observation as `<bundle>/Observation/<id>#componentN`
/// against a resource whose id is `<id>`. A file of such a panel alone keeps
/// its document's issuer: each row of a changed panel from the same issuer names the
/// version it would replace.
#[tokio::test]
async fn a_legacy_component_observation_keeps_its_files_issuer() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let issuer = "urn:synthetic-legacy-panel";
    let bp = ips_resource("alex-bp-1")?;
    let mut bundle = issued_bundle(&mut tx, &fam, issuer, &[&bp]).await?;
    bundle["id"] = json!("panel");
    let (_, summary) = import_file(&mut tx, &env, &fam, &bundle, "panel.json").await?;
    assert_eq!((summary.accepted, summary.queued), (2, 0), "{summary:?}");
    let systolic: Uuid = sqlx::query_scalar("select id from observation where profile_id = $1 and loinc = '8480-6'")
        .bind(fam.profile("alex"))
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut tx = env.tx().await?;
    let mut bp = bp.clone();
    bp["component"][0]["valueQuantity"]["value"] = json!(123);
    let mut changed = issued_bundle(&mut tx, &fam, issuer, &[&bp]).await?;
    changed["id"] = json!("panel-2");
    let (later, summary) = import_file(&mut tx, &env, &fam, &changed, "panel-2.json").await?;
    // The panel's resource changed, so each of its rows waits as a change of its own version.
    assert_eq!(
        (
            summary.accepted,
            summary.queued,
            summary.reasons.get("conflict").copied()
        ),
        (0, 2, Some(2)),
        "the changed panel was not held as a change: {summary:?}"
    );
    let targets = supersedes(&mut tx, later).await?;
    assert!(
        targets.contains(&json!(systolic)) && !targets.contains(&Value::Null),
        "{targets:?}"
    );
    Ok(())
}

/// `bytes` of hex text that does not compress, so it reaches an index at its full length.
fn long_id(seed: &str, bytes: usize) -> String {
    use sha2::{Digest as _, Sha256};
    let mut id = String::new();
    let mut n = 0u32;
    while id.len() < bytes {
        id.push_str(&hex::encode(Sha256::digest(format!("{seed}:{n}"))));
        n += 1;
    }
    id.truncate(bytes);
    id
}

/// Released importers took a Bundle.id of any length. A file with a 4,112-byte Bundle.id imports, and a
/// later file from the same issuer still finds its observation.
#[tokio::test]
async fn a_long_bundle_id_imports_and_keeps_its_issuer() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let issuer = "urn:synthetic-long-bundle";
    let a1c = ips_resource("alex-rivera-hba1c")?;
    let mut bundle = issued_bundle(&mut tx, &fam, issuer, &[&a1c]).await?;
    bundle["id"] = json!(long_id("l", 4112));
    let (_, summary) = import_file(&mut tx, &env, &fam, &bundle, "long.json").await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    let a1c_id: Uuid = sqlx::query_scalar("select id from observation where profile_id = $1 and loinc = '4548-4'")
        .bind(fam.profile("alex"))
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut tx = env.tx().await?;
    let mut again = bundle.clone();
    again["id"] = json!(long_id("m", 4112));
    let (_, repeat) = import_file(&mut tx, &env, &fam, &again, "long-again.json").await?;
    assert_eq!(
        (repeat.accepted, repeat.queued, repeat.reasons.get("duplicate").copied()),
        (0, 0, Some(1)),
        "{repeat:?}"
    );
    let mut a1c = a1c.clone();
    a1c["valueQuantity"]["value"] = json!(6.4);
    let mut changed = issued_bundle(&mut tx, &fam, issuer, &[&a1c]).await?;
    changed["id"] = json!(long_id("n", 4112));
    let (later, summary) = import_file(&mut tx, &env, &fam, &changed, "long-changed.json").await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    assert_eq!(supersedes(&mut tx, later).await?, vec![json!(a1c_id)]);
    Ok(())
}

/// An Observation whose id holds `/Observation/` is found again when a held correction of it is
/// approved, through its document's issuer as in v1.0.4, so approving the correction replaces the
/// version it corrects instead of adding a second current one.
#[tokio::test]
async fn approving_a_correction_of_an_observation_whose_id_holds_a_path_replaces_it() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let issuer = "urn:synthetic-path-id";
    let mut a1c = ips_resource("alex-rivera-hba1c")?;
    a1c["id"] = json!("section/Observation/bp");
    let mut prior = issued_bundle(&mut tx, &fam, issuer, &[&a1c]).await?;
    prior["id"] = json!("prior");
    let (_, summary) = import_file(&mut tx, &env, &fam, &prior, "prior.json").await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    let original: Uuid = sqlx::query_scalar("select id from observation where profile_id = $1 and loinc = '4548-4'")
        .bind(alex)
        .fetch_one(&mut *tx)
        .await?;

    a1c["valueQuantity"]["value"] = json!(6.4);
    let mut reviewed = issued_bundle(&mut tx, &fam, issuer, &[&a1c]).await?;
    reviewed["id"] = json!("reviewed");
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &serde_json::to_vec(&reviewed)?,
        "reviewed.json",
        JSON,
    )
    .await?;
    ownhealth_core::documents::mark_reviewed_ingest(&mut tx, doc).await?;
    let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    let held = items(&mut tx, doc, None).await?;
    let [item] = held.as_slice() else {
        panic!("expected one held observation, got {}", held.len());
    };
    let created = review::accept(&mut tx, item.id, fam.user("alex"), None).await?;
    let current: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "select id, supersedes from observation
         where profile_id = $1 and loinc = '4548-4' and status = 'current'",
    )
    .bind(alex)
    .fetch_all(&mut *tx)
    .await?;
    assert_eq!(
        current,
        vec![(created[0], Some(original))],
        "the approved correction left two current versions"
    );
    Ok(())
}

/// Released importers keyed an ID-less file by the importer that read it: `shl-…` for a SMART Health
/// Link, `doc-…` for an upload or a pull of the same bytes, which share one document. A resource held
/// from the link is the item already open when a pull of the same bytes, or
/// another file from the same issuer, sends it again, with or without an issuer.
#[tokio::test]
async fn a_legacy_link_import_keeps_its_open_items_when_the_same_bytes_are_pulled() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let plan = json!({"resourceType": "CarePlan", "id": "synthetic-linked-plan", "status": "active",
                      "intent": "plan", "subject": {"reference": "Patient/alex-rivera"}});
    let issued = issued_bundle(&mut tx, &fam, "urn:synthetic-link-issuer", &[&plan]).await?;
    // The same bundle with no Patient identifier, id or server address: it names no issuer.
    let mut anonymous = issued.clone();
    let patient = &mut anonymous["entry"][0]["resource"];
    patient.as_object_mut().expect("the Patient").shift_remove("identifier");
    patient.as_object_mut().expect("the Patient").shift_remove("id");
    let mut docs = Vec::new();
    for (bundle, name) in [(&issued, "issued.json"), (&anonymous, "anonymous.json")] {
        assert!(bundle.get("id").is_none(), "an ID-less file");
        let doc = store_doc(
            &mut tx,
            &env.blobs,
            &fam,
            "alex",
            &serde_json::to_vec(bundle)?,
            name,
            JSON,
        )
        .await?;
        let linked = import_card(&mut tx, &fam, doc, "shl-0123456789abcdef", bundle).await?;
        assert_eq!((linked.accepted, linked.queued), (0, 1), "{linked:?}");
        docs.push(doc);
    }
    tx.commit().await?;

    let mut tx = env.tx().await?;
    for (doc, bundle) in docs.iter().zip([&issued, &anonymous]) {
        let pulled = import_card(&mut tx, &fam, *doc, "doc-0123456789ab", bundle).await?;
        assert_eq!(
            (pulled.queued, pulled.reasons.get("duplicate").copied()),
            (0, Some(1)),
            "the pull opened a second item for what the link holds: {pulled:?}"
        );
    }
    // each import is its own transaction, as its job is: a pull locks the profile, and an upload's
    // import takes the history head before the profile (the debug build checks that order)
    tx.commit().await?;
    let mut tx = env.tx().await?;
    let mut elsewhere = issued.clone();
    elsewhere["id"] = json!("synthetic-link-elsewhere");
    let (_, repeat) = import_file(&mut tx, &env, &fam, &elsewhere, "elsewhere.json").await?;
    assert_eq!(
        (repeat.queued, repeat.reasons.get("duplicate").copied()),
        (0, Some(1)),
        "the same issuer's resource was queued twice: {repeat:?}"
    );
    Ok(())
}

/// Shared relatives, their revisions and the shared links still current, household-wide.
async fn shared_state(conn: &mut PgConnection) -> anyhow::Result<(i64, i64, i64)> {
    Ok(sqlx::query_as(
        "select (select count(*) from family_ancestor),
                (select count(distinct change_set) from family_authored_change),
                (select count(*) from family_member where ancestor_id is not null and status = 'current')",
    )
    .fetch_one(conn)
    .await?)
}

/// [`shared_card_relative`] without its shared tag.
fn untagged_card_relative(died: &str) -> Value {
    let mut relative = shared_card_relative(died);
    relative.as_object_mut().expect("the relative").shift_remove("meta");
    relative
}

/// Two untagged relatives with `died` as the death date, from one issuer, as the file `id`.
async fn relatives_file(
    conn: &mut PgConnection,
    fam: &ownhealth_core::demo::Family,
    id: &str,
    died: &str,
) -> anyhow::Result<Value> {
    let mut bundle = issued_bundle(
        conn,
        fam,
        "urn:synthetic-relatives-issuer",
        &[&untagged_card_relative(died), &legacy_relative(died)],
    )
    .await?;
    bundle["id"] = json!(id);
    Ok(bundle)
}

/// Alex already has a grandfather a person shared. A file whose grandfather carries a shared tag
/// that names no ancestor of the household adds its own shared relative (#305) and leaves the
/// person's link alone. FHIR files about a grandfather with no shared tag are the profile's own
/// relatives through every step v1.0.4 knows: the first import, a replay, a changed copy approved
/// with and without edits, and retraction before and after approval. None of them writes a shared
/// relative or an authored change, or withdraws the manual link.
#[tokio::test]
async fn fhir_files_keep_their_relatives_local_and_never_touch_a_manual_shared_relative() -> R {
    use ownhealth_core::family::{self, ancestors};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ingest_structured::retract::retract_document_facts_as_system;

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let actor = fam.user("alex");
    let mut grandfather = family::MemberIn::new(alex, "GGRFTH");
    grandfather.deceased = true;
    grandfather.death_date = Some("1951".into());
    let manual = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(actor))
    });
    let link = ancestors::create(&mut tx, &grandfather, &manual, "person", Some(actor)).await?;
    assert_eq!(shared_state(&mut tx).await?, (1, 1, 1));
    let manual_ancestor = family::get(&mut tx, link.id).await?.and_then(|m| m.ancestor_id);
    let mut tagged = issued_bundle(
        &mut tx,
        &fam,
        "urn:synthetic-relatives-issuer",
        &[&shared_card_relative("1951")],
    )
    .await?;
    tagged["id"] = json!("synthetic-tagged-relatives");
    let (_, summary) = import_file(&mut tx, &env, &fam, &tagged, "tagged.json").await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    let own: Vec<Uuid> = family::list(&mut tx, alex, true)
        .await?
        .into_iter()
        .filter_map(|row| row.ancestor_id)
        .filter(|a| Some(*a) != manual_ancestor)
        .collect();
    assert_eq!(own.len(), 1, "the tagged file adds its own shared relative");
    let shared = shared_state(&mut tx).await?;
    assert_eq!(shared, (2, 1, 2), "no authored change; the person's link stays");
    let local = async |tx: &mut PgConnection| -> anyhow::Result<Vec<Uuid>> {
        let mut ids: Vec<Uuid> = family::list(tx, alex, true)
            .await?
            .into_iter()
            .filter(|row| row.ancestor_id.is_none())
            .map(|row| row.id)
            .collect();
        ids.sort();
        Ok(ids)
    };

    let first = relatives_file(&mut tx, &fam, "synthetic-relatives", "1951").await?;
    let (_, summary) = import_file(&mut tx, &env, &fam, &first, "relatives.json").await?;
    assert_eq!((summary.accepted, summary.queued), (2, 0), "{summary:?}");
    let imported = local(&mut tx).await?;
    assert_eq!(imported.len(), 2, "both copies are Alex's own relatives");
    assert_eq!(shared_state(&mut tx).await?, shared);

    let mut replay = first.clone();
    replay["id"] = json!("synthetic-relatives-again");
    let (_, again) = import_file(&mut tx, &env, &fam, &replay, "again.json").await?;
    assert_eq!(
        (again.accepted, again.queued, again.reasons.get("duplicate").copied()),
        (0, 0, Some(2)),
        "{again:?}"
    );

    // A changed copy names the local relatives, never the shared one; one approval carries an edit.
    let changed = relatives_file(&mut tx, &fam, "synthetic-relatives-changed", "1960").await?;
    let (changed_doc, held) = import_file(&mut tx, &env, &fam, &changed, "changed.json").await?;
    assert_eq!((held.accepted, held.queued), (0, 2), "{held:?}");
    let mut targets = supersedes(&mut tx, changed_doc).await?;
    targets.sort_by_key(Value::to_string);
    let mut expected: Vec<Value> = imported.iter().map(|id| json!(id)).collect();
    expected.sort_by_key(Value::to_string);
    assert_eq!(targets, expected);
    let edits = json!({"notes": "Checked against a fictional register"});
    for (n, item) in items(&mut tx, changed_doc, None).await?.into_iter().enumerate() {
        let edit = (n == 0).then_some(&edits);
        let ids = review::accept(&mut tx, item.id, actor, edit).await?;
        assert_eq!(ids.len(), 1, "{ids:?}");
    }
    let approved = local(&mut tx).await?;
    assert_eq!(approved.len(), 2);
    assert!(
        approved.iter().all(|id| !imported.contains(id)),
        "the changed copy replaced both"
    );
    assert_eq!(shared_state(&mut tx).await?, shared);

    // Retraction, then approval: the file's relatives were only held, so nothing local changes.
    let later = relatives_file(&mut tx, &fam, "synthetic-relatives-later", "1970").await?;
    let (later_doc, held) = import_file(&mut tx, &env, &fam, &later, "later.json").await?;
    assert_eq!((held.accepted, held.queued), (0, 2), "{held:?}");
    retract_document_facts_as_system(&mut tx, later_doc, "synthetic withdrawal").await?;
    assert_eq!(local(&mut tx).await?, approved);
    for item in items(&mut tx, later_doc, None).await? {
        let mut attempt = sqlx::Connection::begin(&mut *tx).await?;
        // The held item still approves, and it adds a relative to Alex's profile only.
        let ids = review::accept(&mut attempt, item.id, actor, None).await?;
        let [id] = ids.as_slice() else {
            anyhow::bail!("expected one relative, got {ids:?}");
        };
        let row = family::get(&mut attempt, *id).await?.expect("the approved relative");
        assert_eq!(
            (row.profile_id, row.status.as_str(), row.ancestor_id),
            (alex, "current", None)
        );
        assert_eq!(shared_state(&mut attempt).await?, shared);
        attempt.rollback().await?;
    }
    assert_eq!(local(&mut tx).await?, approved);
    assert_eq!(shared_state(&mut tx).await?, shared);

    // Approval, then retraction: the approved relatives go with their file.
    let last = relatives_file(&mut tx, &fam, "synthetic-relatives-last", "1980").await?;
    let (last_doc, held) = import_file(&mut tx, &env, &fam, &last, "last.json").await?;
    assert_eq!((held.accepted, held.queued), (0, 2), "{held:?}");
    let mut from_last = Vec::new();
    for item in items(&mut tx, last_doc, None).await? {
        from_last.extend(review::accept(&mut tx, item.id, actor, None).await?);
    }
    assert_eq!(from_last.len(), 2);
    retract_document_facts_as_system(&mut tx, last_doc, "synthetic withdrawal").await?;
    for id in &from_last {
        let row = family::get(&mut tx, *id).await?.expect("approved relative");
        assert_eq!(row.status, "retracted");
    }
    assert_eq!(shared_state(&mut tx).await?, shared);
    let kept = family::get(&mut tx, link.id).await?.expect("the manual shared link");
    assert_eq!(kept.status, "current");
    assert_eq!(kept.death_date.as_deref(), Some("1951"));
    Ok(())
}

/// A family item held before this version has no `vital_dates` marker and is approved under the
/// v1.0.4 checks: a death age above the years since birth still goes through, and a reviewer's edit
/// of the birth year keeps the recorded death age. The same item queued by this version is refused,
/// and the same edit of it drops the age the new birth year rules out.
#[tokio::test]
async fn a_family_item_held_before_this_version_is_approved_under_its_old_checks() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let reviewer = fam.user("alex");
    let item = async |tx: &mut PgConnection, id: &str, marked: bool, born: i32| -> anyhow::Result<Uuid> {
        let mut payload = json!({
            "projection": "family_member",
            "member": {
                "profile_id": profile, "relationship": "FTH", "born_year": born,
                "deceased": true, "death_age": 80,
            },
            "src": {
                "profile_id": profile, "kind": "fhir_import", "actor_kind": "user", "actor_id": reviewer,
                "label": "Synthetic FHIR import", "import_ref": format!("urn:labnorte/FamilyMemberHistory/{id}"),
            },
            "resource_type": "FamilyMemberHistory",
        });
        if marked {
            payload["vital_dates"] = json!(true);
        }
        Ok(review::create_item(
            tx,
            &review::ReviewItemIn {
                kind: "fhir_unmapped".into(),
                household_id: Some(fam.household_id),
                profile_id: Some(profile),
                payload,
                ..review::ReviewItemIn::default()
            },
        )
        .await?)
    };
    let legacy = item(&mut tx, "synthetic-legacy-age", false, 2000).await?;
    let accepted = review::accept(&mut tx, legacy, reviewer, None).await?;
    let [row] = accepted.as_slice() else {
        anyhow::bail!("expected one relative, got {accepted:?}");
    };
    let row = ownhealth_core::family::get(&mut tx, *row).await?.expect("the relative");
    assert_eq!((row.born_year, row.death_age), (Some(2000), Some(80)));

    let current = item(&mut tx, "synthetic-current-age", true, 2000).await?;
    let mut attempt = sqlx::Connection::begin(&mut *tx).await?;
    let refused = review::accept(&mut attempt, current, reviewer, None).await;
    attempt.rollback().await?;
    assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");

    // Born 1940, died at 80; the reviewer corrects only the birth year to 2000.
    let edit = json!({"born_year": 2000});
    let approve_edited = async |tx: &mut PgConnection, id: Uuid| -> anyhow::Result<ownhealth_core::family::Member> {
        let accepted = review::accept(tx, id, reviewer, Some(&edit)).await?;
        let [row] = accepted.as_slice() else {
            anyhow::bail!("expected one relative, got {accepted:?}");
        };
        Ok(ownhealth_core::family::get(tx, *row).await?.expect("the relative"))
    };
    let legacy_edited = item(&mut tx, "synthetic-legacy-edited", false, 1940).await?;
    let row = approve_edited(&mut tx, legacy_edited).await?;
    assert_eq!(
        (row.born_year, row.death_age, row.deceased),
        (Some(2000), Some(80), true)
    );
    let current_edited = item(&mut tx, "synthetic-current-edited", true, 1940).await?;
    let row = approve_edited(&mut tx, current_edited).await?;
    assert_eq!((row.born_year, row.death_age, row.deceased), (Some(2000), None, true));
    Ok(())
}

/// A diagnosis or medicine a release before this one held for review with its end before its start
/// is approved as a new import of it would be: the end is dropped from the columns and the stored
/// resource, and the item is flagged with the same check. An end the reviewer types is checked.
#[tokio::test]
async fn a_held_record_ending_before_it_starts_is_approved_without_the_end() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let reviewer = fam.user("alex");
    let held = async |tx: &mut PgConnection, id: &str, kind: &str, record: Value| -> anyhow::Result<Uuid> {
        let mut record = record;
        record["profile_id"] = json!(profile);
        Ok(review::create_item(
            tx,
            &review::ReviewItemIn {
                kind: "fhir_unmapped".into(),
                household_id: Some(fam.household_id),
                profile_id: Some(profile),
                payload: json!({
                    "projection": "record",
                    "record_kind": kind,
                    "record": record,
                    "checks": [],
                    "src": {
                        "profile_id": profile, "kind": "fhir_import", "actor_kind": "user", "actor_id": reviewer,
                        "label": "Synthetic FHIR import", "import_ref": format!("urn:labnorte/{kind}/{id}"),
                    },
                }),
                ..review::ReviewItemIn::default()
            },
        )
        .await?)
    };
    let condition = json!({
        "text": "Synthetic asthma", "clinical_status": "resolved", "verification_status": "confirmed",
        "onset": "2020-02-01", "abatement": "2019-01-01",
        "fhir": {"resourceType": "Condition", "id": "synthetic-reversed", "code": {"text": "Synthetic asthma"},
                 "onsetDateTime": "2020-02-01", "abatementDateTime": "2019-01-01"},
    });
    let item = held(&mut tx, "synthetic-reversed", "condition", condition.clone()).await?;
    let accepted = review::accept(&mut tx, item, reviewer, None).await?;
    let [id] = accepted.as_slice() else {
        anyhow::bail!("expected one condition, got {accepted:?}");
    };
    let row = ownhealth_core::records::get_record(&mut tx, "condition", *id)
        .await?
        .expect("the condition");
    assert_eq!(
        (row["onset"].as_str(), row["abatement"].as_str()),
        (Some("2020-02-01"), None)
    );
    assert!(row["fhir"].get("abatementDateTime").is_none(), "{}", row["fhir"]);
    let flagged = review::get_item(&mut tx, item).await?.expect("the item");
    assert_eq!(flagged.payload["checks"][0]["name"], "abatement", "{}", flagged.payload);
    assert_eq!(flagged.payload["checks"][0]["ok"], false);

    let medicine = json!({
        "name": "Synthetic levothyroxine", "med_status": "stopped",
        "started": "2020-03-01", "stopped": "2020-01-01",
        "fhir": {"resourceType": "MedicationStatement", "id": "synthetic-reversed-med", "status": "completed",
                 "medicationCodeableConcept": {"text": "Synthetic levothyroxine"},
                 "effectivePeriod": {"start": "2020-03-01", "end": "2020-01-01"}},
    });
    let item = held(&mut tx, "synthetic-reversed-med", "medication", medicine).await?;
    let accepted = review::accept(&mut tx, item, reviewer, None).await?;
    let [id] = accepted.as_slice() else {
        anyhow::bail!("expected one medicine, got {accepted:?}");
    };
    let row = ownhealth_core::records::get_record(&mut tx, "medication", *id)
        .await?
        .expect("the medicine");
    assert_eq!(
        (row["started"].as_str(), row["stopped"].as_str()),
        (Some("2020-03-01"), None)
    );
    assert!(row["fhir"]["effectivePeriod"].get("end").is_none(), "{}", row["fhir"]);

    // Review and the forms use the same edit cases. A null expected pair means refusal.
    let cases: Vec<Value> = serde_json::from_str(include_str!("../../../../fixtures/date-range-edits.json"))?;
    for case in cases {
        let mut held_record = condition.clone();
        held_record["onset"] = case["saved"][0].clone();
        held_record["abatement"] = case["saved"][1].clone();
        held_record["fhir"]["id"] = json!("synthetic-range-edit");
        held_record["fhir"]["onsetDateTime"] = case["saved"][0].clone();
        held_record["fhir"]["abatementDateTime"] = case["saved"][1].clone();
        let mut attempt = sqlx::Connection::begin(&mut *tx).await?;
        let item = held(&mut attempt, "synthetic-range-edit", "condition", held_record).await?;
        let result = review::accept(&mut attempt, item, reviewer, Some(&case["edit"])).await;
        if case["expected"].is_null() {
            assert!(matches!(result, Err(Error::DateRange { .. })), "{case}: {result:?}");
        } else {
            let accepted = result?;
            let [id] = accepted.as_slice() else {
                anyhow::bail!("{case}: expected one condition, got {accepted:?}");
            };
            let row = ownhealth_core::records::get_record(&mut attempt, "condition", *id)
                .await?
                .expect("the condition");
            assert_eq!(json!([row["onset"], row["abatement"]]), case["expected"], "{case}");
        }
        attempt.rollback().await?;
    }
    Ok(())
}

/// A relative a release before this one held with a condition older than the relative is approved
/// as it came, both from before 1.0.5 (no marker) and from 1.0.5 (`vital_dates` only, which checked
/// the dates but never the onset); the same item queued by this release (`onset_limit` too) is
/// refused, naming both ages.
#[tokio::test]
async fn a_family_item_held_before_the_onset_limit_is_approved_as_it_came() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let reviewer = fam.user("alex");
    use chrono::Datelike;
    let born = chrono::Utc::now().date_naive().year() - 68;
    let item = async |tx: &mut PgConnection, id: &str, markers: &[&str]| -> anyhow::Result<Uuid> {
        let mut payload = json!({
            "projection": "family_member",
            "member": {
                "profile_id": profile, "relationship": "FTH", "born_year": born,
                "conditions": [{"kind": "mi", "onset_age": 99}],
            },
            "src": {
                "profile_id": profile, "kind": "fhir_import", "actor_kind": "user", "actor_id": reviewer,
                "label": "Synthetic FHIR import", "import_ref": format!("urn:labnorte/FamilyMemberHistory/{id}"),
            },
            "resource_type": "FamilyMemberHistory",
        });
        for m in markers {
            payload[*m] = json!(true);
        }
        Ok(review::create_item(
            tx,
            &review::ReviewItemIn {
                kind: "fhir_unmapped".into(),
                household_id: Some(fam.household_id),
                profile_id: Some(profile),
                payload,
                ..review::ReviewItemIn::default()
            },
        )
        .await?)
    };
    for (id, markers) in [
        ("synthetic-legacy-onset", &[][..]),
        ("synthetic-1-0-5-onset", &["vital_dates"][..]),
    ] {
        let held = item(&mut tx, id, markers).await?;
        let accepted = review::accept(&mut tx, held, reviewer, None).await?;
        let [row] = accepted.as_slice() else {
            anyhow::bail!("{id}: expected one relative, got {accepted:?}");
        };
        let row = ownhealth_core::family::get(&mut tx, *row).await?.expect("the relative");
        assert_eq!(row.conditions.first().and_then(|c| c.onset_age), Some(99), "{id}");
    }

    let current = item(&mut tx, "synthetic-current-onset", &["vital_dates", "onset_limit"]).await?;
    let mut attempt = sqlx::Connection::begin(&mut *tx).await?;
    let refused = review::accept(&mut attempt, current, reviewer, None).await;
    attempt.rollback().await?;
    assert!(
        matches!(&refused, Err(Error::Invalid(m)) if m.contains("onset_age 99 is above the relative's age (68)")),
        "{refused:?}"
    );
    Ok(())
}

/// A file that 1.0.4 could read stores the relative 1.0.4 stored: an onset age of 42.8 years is 43,
/// and a condition that contributed to death leaves a relative the file does not mark deceased living.
#[tokio::test]
async fn an_imported_relative_keeps_the_1_0_4_onset_age_and_deceased_flag() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let relative = json!({
        "resourceType": "FamilyMemberHistory", "id": "synthetic-parity-relative", "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": ownhealth_core::family::ROLE_CODE, "code": "FTH"}]},
        "condition": [{"code": {"coding": [{"system": "http://snomed.info/sct", "code": "22298006"}]},
                       "onsetAge": {"value": 42.8, "unit": "a"}, "contributedToDeath": true}]
    });
    let bundle = issued_bundle(&mut tx, &fam, "urn:synthetic-parity-issuer", &[&relative]).await?;
    let (_, summary) = import_file(&mut tx, &env, &fam, &bundle, "parity.json").await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    let row = ownhealth_core::family::list(&mut tx, alex, true)
        .await?
        .pop()
        .expect("the relative");
    assert!(!row.deceased);
    assert_eq!(row.death_age, None);
    assert_eq!(row.conditions.0[0].onset_age, Some(43));
    assert_eq!(row.conditions.0[0].contributed_to_death, Some(true));
    Ok(())
}

/// A file 1.0.4 imported still imports when the years since the relative's birth rule out its age
/// at death (born 2000, died at 80), and a malformed bornDate still gives its year. The relative
/// keeps what 1.0.4 stored, whether the file is accepted at once or held and approved.
#[tokio::test]
async fn a_file_whose_dates_disagree_imports_what_1_0_4_stored() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let relatives = [
        json!({
            "resourceType": "FamilyMemberHistory", "id": "synthetic-late-age", "status": "completed",
            "patient": {"reference": "Patient/alex-rivera"}, "bornDate": "2000",
            "deceasedAge": {"value": 80, "unit": "a"},
            "relationship": {"coding": [{"system": ownhealth_core::family::ROLE_CODE, "code": "FTH"}]}
        }),
        json!({
            "resourceType": "FamilyMemberHistory", "id": "synthetic-malformed-birth", "status": "completed",
            "patient": {"reference": "Patient/alex-rivera"}, "bornDate": "1940-13",
            "relationship": {"coding": [{"system": ownhealth_core::family::ROLE_CODE, "code": "MTH"}]}
        }),
    ];
    // (relationship, birth year, death age, deceased)
    type Stored = (String, Option<i32>, Option<i32>, bool);
    let stored = async |tx: &mut PgConnection| -> anyhow::Result<Vec<Stored>> {
        let mut rows: Vec<_> = ownhealth_core::family::list(tx, alex, true)
            .await?
            .into_iter()
            .map(|m| (m.relationship, m.born_year, m.death_age, m.deceased))
            .collect();
        rows.sort();
        Ok(rows)
    };
    let v1_0_4 = vec![
        ("FTH".to_string(), Some(2000), Some(80), true),
        ("MTH".to_string(), Some(1940), None, false),
    ];
    // Corrections that leave the dates as stored keep them: every field sent again (REST), then a
    // notes-only patch that keeps the stored age (MCP). Both go through `normalized_correction`.
    let correct_father = async |tx: &mut PgConnection| -> anyhow::Result<Option<i32>> {
        use ownhealth_core::family::{self, LinkChange, MemberIn};
        use ownhealth_core::provenance::{SrcIn, SrcRef};
        let source = SrcRef::New(SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(None)
        });
        let mut age = None;
        for resent in [true, false] {
            let father = family::list(&mut *tx, alex, true)
                .await?
                .into_iter()
                .find(|m| m.relationship == "FTH")
                .expect("the imported father");
            let mut next = MemberIn::new(alex, "FTH");
            (next.born_year, next.born_date, next.deceased) = (father.born_year, father.born_date.clone(), true);
            next.death_age = father.death_age.filter(|_| resent);
            next.notes = Some(format!("Checked against the register ({resent})."));
            let next = next.normalized_correction(Some(&father), father.death_age)?;
            let done = family::supersede(
                &mut *tx,
                father.id,
                &next,
                &source,
                "person",
                "corrected",
                LinkChange::Keep,
            )
            .await?;
            age = family::get(&mut *tx, done.id).await?.and_then(|m| m.death_age);
        }
        Ok(age)
    };

    let mut accepted = sqlx::Connection::begin(&mut *tx).await?;
    let bundle = issued_bundle(
        &mut accepted,
        &fam,
        "urn:synthetic-dates-issuer",
        &[&relatives[0], &relatives[1]],
    )
    .await?;
    let (_, summary) = import_file(&mut accepted, &env, &fam, &bundle, "dates.json").await?;
    assert_eq!((summary.accepted, summary.queued), (2, 0), "{summary:?}");
    assert_eq!(stored(&mut accepted).await?, v1_0_4);
    assert_eq!(correct_father(&mut accepted).await?, Some(80));
    accepted.rollback().await?;

    let bundle = issued_bundle(
        &mut tx,
        &fam,
        "urn:synthetic-dates-issuer",
        &[&relatives[0], &relatives[1]],
    )
    .await?;
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &serde_json::to_vec(&bundle)?,
        "dates-held.json",
        JSON,
    )
    .await?;
    ownhealth_core::documents::mark_reviewed_ingest(&mut tx, doc).await?;
    let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 2), "{summary:?}");
    let reviewer = fam.user("alex");
    for item in items(&mut tx, doc, None).await? {
        review::accept(&mut tx, item.id, reviewer, None).await?;
    }
    assert_eq!(stored(&mut tx).await?, v1_0_4);
    assert_eq!(correct_father(&mut tx).await?, Some(80));
    Ok(())
}

/// Matching skips shared links, so a file's relative never resolves to one. Here a link that holds
/// the file's own resource (only a build that shared imports could write it) gives no match: the
/// same file again adds the relative to the profile instead of being a duplicate of the link.
#[tokio::test]
async fn matching_never_resolves_a_relative_to_a_shared_link() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let relative = json!({
        "resourceType": "FamilyMemberHistory", "id": "synthetic-fenced-relative", "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"}, "deceasedBoolean": true,
        "relationship": {"coding": [{"system": ownhealth_core::family::ROLE_CODE, "code": "GGRFTH"}]}
    });
    let mut bundle = issued_bundle(&mut tx, &fam, "urn:synthetic-fence-issuer", &[&relative]).await?;
    bundle["id"] = json!("synthetic-fence-file");
    let (_, first) = import_file(&mut tx, &env, &fam, &bundle, "fence.json").await?;
    assert_eq!((first.accepted, first.queued), (1, 0), "{first:?}");
    let row = ownhealth_core::family::list(&mut tx, alex, true)
        .await?
        .pop()
        .expect("the relative");
    let ancestor: Uuid = sqlx::query_scalar("insert into family_ancestor (household_id) values ($1) returning id")
        .bind(fam.household_id)
        .fetch_one(&mut *tx)
        .await?;
    // Rows are immutable to the app; this writes the state such a build left behind.
    sqlx::query("alter table family_member disable trigger family_member_lifecycle")
        .execute(&mut *tx)
        .await?;
    // A shared link keeps its facts in the revision; the row keeps only the received resource.
    sqlx::query(
        "update family_member set ancestor_id = $1, link_kind = 'manual', linked_in = 0, manual_in = 0, display_name = null, sex_at_birth = null,
                born_year = null, death_age = null, born_date = null, born_precision = null,
                born_place = null, death_date = null, death_precision = null, death_place = null,
                notes = null, conditions = '[]', sensitivity = '{}'
         where id = $2",
    )
    .bind(ancestor)
    .bind(row.id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("alter table family_member enable trigger family_member_lifecycle")
        .execute(&mut *tx)
        .await?;

    bundle["id"] = json!("synthetic-fence-file-again");
    let (_, again) = import_file(&mut tx, &env, &fam, &bundle, "fence-again.json").await?;
    assert_eq!(
        (again.accepted, again.queued, again.reasons.get("duplicate")),
        (1, 0, None),
        "the import matched a shared link: {again:?}"
    );
    let local: Vec<_> = ownhealth_core::family::list(&mut tx, alex, true)
        .await?
        .into_iter()
        .filter(|member| member.ancestor_id.is_none())
        .collect();
    assert_eq!(local.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_held_observation_correction_matches_the_full_reference() -> R {
    observation_correction(
        "bundle-a",
        "bundle-b",
        "section-a/Observation/bp",
        "section-b/Observation/bp",
    )
    .await?;
    observation_correction("bundle-a/section-a", "bundle-b/section-b", "bp", "bp").await
}

async fn observation_correction(a_bundle: &str, b_bundle: &str, a_id: &str, b_id: &str) -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let issuer = "urn:synthetic-path-collision";
    let mut a = ips_resource("alex-rivera-hba1c")?;
    a["id"] = json!(a_id);
    let mut b = a.clone();
    b["id"] = json!(b_id);
    b["effectiveDateTime"] = json!("2026-05-13T08:00:00Z");
    b["valueQuantity"]["value"] = json!(6.1);

    tx.commit().await?;
    let mut originals = Vec::new();
    for (key, resource) in [(a_bundle, &a), (b_bundle, &b)] {
        let mut tx = env.tx().await?;
        let mut bundle = issued_bundle(&mut tx, &fam, issuer, &[resource]).await?;
        bundle["id"] = json!(key);
        let (doc, summary) = import_file(&mut tx, &env, &fam, &bundle, "synthetic.json").await?;
        assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
        let id: Uuid = sqlx::query_scalar("select id from observation where document_id = $1")
            .bind(doc)
            .fetch_one(&mut *tx)
            .await?;
        originals.push(id);
        tx.commit().await?;
    }
    // The second original sorts first in the old suffix lookup.
    let mut tx = env.tx().await?;
    a["valueQuantity"]["value"] = json!(6.4);
    let held = hold_reviewed_resource(&mut tx, &env, &fam, a_bundle, issuer, &a).await?;
    let replacement = review::accept(&mut tx, held.id, fam.user("alex"), None).await?[0];
    let supersedes: Uuid = sqlx::query_scalar("select supersedes from observation where id = $1")
        .bind(replacement)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(supersedes, originals[0]);
    let unrelated: String = sqlx::query_scalar("select status from observation where id = $1")
        .bind(originals[1])
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(unrelated, "current");
    Ok(())
}

#[tokio::test]
async fn a_direct_observation_import_keeps_legacy_bundle_paths_separate() -> R {
    direct_observation_with_legacy_source("bundle-a/section-a", "bundle-b/section-b", "bp", false).await
}

#[tokio::test]
async fn a_direct_observation_import_keeps_legacy_resource_paths_separate() -> R {
    direct_observation_with_legacy_source("bundle-a", "bundle-b", "section-b/Observation/bp", false).await
}

#[tokio::test]
async fn a_direct_observation_import_still_matches_unpathed_legacy_reexports() -> R {
    direct_observation_with_legacy_source("bundle-a", "bundle-b", "bp", true).await
}

async fn direct_observation_with_legacy_source(
    incoming_bundle: &str,
    legacy_bundle: &str,
    legacy_id: &str,
    same_observation: bool,
) -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut observation = ips_resource("alex-rivera-hba1c")?;
    observation["id"] = json!(legacy_id);
    let mut bundle = issued_bundle(&mut tx, &fam, "urn:synthetic-legacy-path", &[&observation]).await?;
    bundle["id"] = json!(legacy_bundle);
    let (legacy, summary) = import_file(&mut tx, &env, &fam, &bundle, "legacy.json").await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");

    // Recreate the source and document flags written before migration 1392.
    sqlx::query("update document set flags = flags - 'fhir_bundles' where id = $1")
        .bind(legacy)
        .execute(&mut *tx)
        .await?;
    let legacy_ref: String =
        sqlx::query_scalar("update src set fhir_bundle_key = null where document_id = $1 returning import_ref")
            .bind(legacy)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(legacy_ref, format!("{legacy_bundle}/Observation/{legacy_id}"));
    let original = obs(&mut tx, fam.profile("alex")).await?.remove(0).id;

    observation["id"] = json!("bp");
    observation["effectiveDateTime"] = json!("2026-05-13T08:00:00Z");
    observation["valueQuantity"]["value"] = json!(6.4);
    bundle["id"] = json!(incoming_bundle);
    bundle["entry"][1]["resource"] = observation;
    let (incoming, summary) = import_file(&mut tx, &env, &fam, &bundle, "incoming.json").await?;
    let held = items(&mut tx, incoming, Some("candidate_row")).await?;
    if same_observation {
        assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
        assert_eq!(held[0].payload["supersedes"], json!(original));
        review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;
    } else {
        assert!(
            held.iter().all(|item| item.payload["supersedes"].is_null()),
            "an unrelated Observation was queued as a correction of {legacy_ref}"
        );
        assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    }
    let rows = obs(&mut tx, fam.profile("alex")).await?;
    assert_eq!(rows.len(), 2);
    let original = rows
        .iter()
        .find(|row| row.id == original)
        .expect("original Observation");
    assert_eq!(original.status, if same_observation { "superseded" } else { "current" });
    Ok(())
}

#[tokio::test]
async fn a_pending_observation_matches_a_numeric_id_reexported_as_text() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut observation = ips_resource("alex-rivera-hba1c")?;
    observation["id"] = json!(42);
    let mut bundle = issued_bundle(&mut tx, &fam, "urn:synthetic-numeric-id", &[&observation]).await?;
    bundle["id"] = json!("original");
    let (_, first) = import_file(&mut tx, &env, &fam, &bundle, "original.json").await?;
    assert_eq!((first.accepted, first.queued), (1, 0), "{first:?}");
    let original = obs(&mut tx, fam.profile("alex")).await?.remove(0).id;

    bundle["id"] = json!("changed");
    observation["valueQuantity"]["value"] = json!(6.4);
    bundle["entry"][1]["resource"] = observation.clone();
    let (doc, changed) = import_file(&mut tx, &env, &fam, &bundle, "changed.json").await?;
    assert_eq!((changed.accepted, changed.queued), (0, 1), "{changed:?}");
    let held = items(&mut tx, doc, Some("candidate_row")).await?.remove(0);
    assert_eq!(held.payload["supersedes"], json!(original));
    assert_eq!(held.payload["observation"]["fhir"]["id"], json!(42));

    bundle["id"] = json!("reexport");
    observation["id"] = json!("42");
    observation["valueQuantity"]["value"] = json!(6.5);
    bundle["entry"][1]["resource"] = observation;
    let (doc, reexport) = import_file(&mut tx, &env, &fam, &bundle, "reexport.json").await?;
    assert_eq!(reexport.reasons.get("duplicate"), Some(&1), "{reexport:?}");
    assert!(items(&mut tx, doc, Some("candidate_row")).await?.is_empty());
    let earlier = review::get_item(&mut tx, held.id).await?.expect("the first correction");
    assert_eq!(earlier.status, "open");
    assert_eq!(earlier.payload, held.payload);
    Ok(())
}

/// `resource` from `issuer`, imported for review: its held items, one per mapped row, in the order
/// of their import references (the panel's own value, then `#component0`, `#component1`, ...).
async fn hold_reviewed_rows(
    conn: &mut PgConnection,
    env: &Env,
    fam: &ownhealth_core::demo::Family,
    export: &str,
    issuer: &str,
    resource: &Value,
) -> anyhow::Result<Vec<ReviewItem>> {
    let mut patient = ips_resource("alex-rivera")?;
    patient["identifier"] = json!([{"system": issuer, "value": "synthetic-alex"}]);
    let bundle = json!({
        "resourceType": "Bundle", "id": export, "type": "collection",
        "entry": [{"resource": patient}, {"resource": resource}],
    });
    let doc = store_doc(
        conn,
        &env.blobs,
        fam,
        "alex",
        &serde_json::to_vec(&bundle)?,
        "synthetic.json",
        JSON,
    )
    .await?;
    ownhealth_core::documents::mark_reviewed_ingest(conn, doc).await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    assert_eq!(summary.accepted, 0, "{summary:?}");
    let mut held = items(conn, doc, None).await?;
    held.sort_by_key(|item| {
        item.payload["src"]["import_ref"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    });
    Ok(held)
}

/// The row an accept stored: its flag, unit, stored resource, the resource as sent, and the part of
/// the resource it came from (`#component<n>`, or "" for the resource's own value).
async fn stored_row(
    conn: &mut PgConnection,
    id: Uuid,
) -> anyhow::Result<(Option<String>, Option<String>, Value, Value, String)> {
    let (flag, unit, fhir, sent, import_ref): (Option<String>, Option<String>, Value, Option<Value>, Option<String>) =
        sqlx::query_as(
            "select o.interpretation, o.unit_ucum, o.fhir, o.source_fhir, s.import_ref \
             from observation o join src s on s.id = o.src_id where o.id = $1",
        )
        .bind(id)
        .fetch_one(conn)
        .await?;
    let part = import_ref
        .as_deref()
        .and_then(|r| r.rsplit_once('#'))
        .map_or(String::new(), |(_, p)| format!("#{p}"));
    Ok((flag, unit, fhir, sent.unwrap_or(Value::Null), part))
}

fn ucum(value: f64, unit: &str, code: &str) -> Value {
    json!({"value": value, "unit": unit, "system": "http://unitsofmeasure.org", "code": code})
}

fn flag_coding(code: &str) -> Value {
    json!([{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ObservationInterpretation", "code": code}]}])
}

fn lab_coded(loinc: &str) -> Value {
    json!({"coding": [{"system": "http://loinc.org", "code": loinc}]})
}

fn lab_panel(id: &str, components: Vec<Value>) -> Value {
    json!({
        "resourceType": "Observation", "id": id, "status": "final",
        "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
        "code": lab_coded("24323-8"),
        "effectiveDateTime": "2026-05-12T09:00:00+02:00",
        "component": components,
    })
}

/// Make rederive store `id` again: a flag rederive does not give it, which it supersedes. Rows are
/// immutable, so the trigger is bypassed for this one update.
async fn stale_flag(conn: &mut PgConnection, id: Uuid) -> R {
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *conn)
        .await?;
    sqlx::query("update observation set interpretation = 'L' where id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("set local session_replication_role = origin")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn current_successor(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Uuid> {
    Ok(
        sqlx::query_scalar("select id from observation where supersedes = $1 and status = 'current'")
            .bind(id)
            .fetch_one(conn)
            .await?,
    )
}

/// A range sent with a long-form display unit and its UCUM code is exported with that code on
/// each endpoint, so the exported result imported again keeps its unit and its flag.
#[tokio::test]
async fn an_exported_long_form_unit_imports_again_with_its_flag() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let long = "milligrams per deciliter";
    let sent = json!({
        "resourceType": "Observation", "id": "synthetic-glucose", "status": "final",
        "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
        "code": lab_coded("2345-7"),
        "effectiveDateTime": "2026-05-12T09:00:00+02:00",
        "valueQuantity": ucum(120.0, long, "mg/dL"),
        "referenceRange": [{"low": ucum(70.0, long, "mg/dL"), "high": ucum(100.0, long, "mg/dL")}],
    });
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "first", "urn:labnorte", &sent).await?;
    let first = review::accept(&mut tx, held[0].id, reviewer, None).await?[0];
    let (flag, _, exported, _, _) = stored_row(&mut tx, first).await?;
    assert_eq!(flag.as_deref(), Some("H"));
    for end in ["low", "high"] {
        let q = &exported["referenceRange"][0][end];
        assert_eq!(
            (q["unit"].as_str(), q["code"].as_str()),
            (Some(long), Some("mg/dL")),
            "{q}"
        );
        assert_eq!(q["system"], "http://unitsofmeasure.org", "{q}");
    }
    // imported again with no flag of its own: only the range it carries can judge it
    let mut again = exported.clone();
    again["id"] = json!("synthetic-glucose-reexport");
    again
        .as_object_mut()
        .expect("an Observation")
        .shift_remove("interpretation");
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "reexport", "urn:synthetic-lab-b", &again).await?;
    let second = review::accept(&mut tx, held[0].id, reviewer, None).await?[0];
    let (flag, _, _, _, _) = stored_row(&mut tx, second).await?;
    assert_eq!(flag.as_deref(), Some("H"), "the exported range lost its unit on import");
    let (low, high, basis): (Option<f64>, Option<f64>, Option<Value>) =
        sqlx::query_as("select ref_low::float8, ref_high::float8, ref_basis from observation where id = $1")
            .bind(second)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!((low, high), (Some(70.0), Some(100.0)));
    assert_eq!(basis.as_ref().map(|b| &b["unit"]), Some(&json!("mg/dL")), "{basis:?}");
    Ok(())
}

/// A reviewer's edit of one panel component changes that component of the stored resource; the
/// resource as sent stays as sent on every row of the panel, through rederive, so the same panel
/// sent again is no change.
#[tokio::test]
async fn an_edited_panel_component_keeps_the_resource_as_sent() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let range = json!([{"low": ucum(70.0, "mg/dL", "mg/dL"), "high": ucum(100.0, "mg/dL", "mg/dL")}]);
    let sent = lab_panel(
        "synthetic-panel-edit",
        vec![
            json!({"code": lab_coded("2345-7"), "valueQuantity": ucum(120.0, "mg/dL", "mg/dL"), "referenceRange": range}),
            json!({"code": lab_coded("718-7"), "valueQuantity": ucum(14.0, "g/dL", "g/dL")}),
        ],
    );
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "first", "urn:labnorte", &sent).await?;
    assert_eq!(held.len(), 2);
    let edited = review::accept(&mut tx, held[0].id, reviewer, Some(&json!({"value_num": "130"}))).await?[0];
    let other = review::accept(&mut tx, held[1].id, reviewer, None).await?[0];
    let (_, _, fhir, as_sent, part) = stored_row(&mut tx, edited).await?;
    assert_eq!(part, "#component0");
    assert_eq!(as_sent, sent, "source_fhir is not the resource as sent");
    assert_eq!(
        fhir["component"][0]["valueQuantity"]["value"].as_f64(),
        Some(130.0),
        "{fhir}"
    );
    assert!(
        fhir.get("valueQuantity").is_none(),
        "the component's edit went to the resource: {fhir}"
    );
    assert_eq!(fhir["component"][1], sent["component"][1]);
    let (_, _, _, other_sent, _) = stored_row(&mut tx, other).await?;
    assert_eq!(
        other_sent, as_sent,
        "the panel's rows no longer share the resource as sent"
    );

    stale_flag(&mut tx, edited).await?;
    assert!(ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await? >= 1);
    let rederived = current_successor(&mut tx, edited).await?;
    let (_, _, fhir, as_sent, _) = stored_row(&mut tx, rederived).await?;
    assert_eq!(as_sent, sent);
    assert_eq!(
        fhir["component"][0]["valueQuantity"]["value"].as_f64(),
        Some(130.0),
        "{fhir}"
    );

    let again = hold_reviewed_rows(&mut tx, &env, &fam, "again", "urn:labnorte", &sent).await?;
    for item in again {
        let result = review::accept(&mut tx, item.id, reviewer, None).await?;
        assert!(
            result.is_empty(),
            "the panel sent again replaced a reviewed row: {result:?}"
        );
    }
    Ok(())
}

/// Each row of a panel stores its own judgment on its own component, whatever the components'
/// codes (two with one LOINC) or value types (an integer beside quantities).
#[tokio::test]
async fn each_panel_component_stores_its_own_judgment() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let range = json!([{"low": ucum(70.0, "mg/dL", "mg/dL"), "high": ucum(100.0, "mg/dL", "mg/dL")}]);
    let sent = lab_panel(
        "synthetic-panel-judged",
        vec![
            json!({"code": lab_coded("2345-7"), "valueQuantity": ucum(120.0, "mg/dL", "mg/dL"),
                   "referenceRange": range, "interpretation": flag_coding("N")}),
            json!({"code": lab_coded("2345-7"), "valueQuantity": ucum(80.0, "mg/dL", "mg/dL"),
                   "referenceRange": range, "interpretation": flag_coding("H")}),
            json!({"code": lab_coded("5821-4"), "valueInteger": 9,
                   "referenceRange": [{"high": {"value": 5}}], "interpretation": flag_coding("N")}),
        ],
    );
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "first", "urn:labnorte", &sent).await?;
    assert_eq!(held.len(), 3);
    for item in held {
        let id = review::accept(&mut tx, item.id, reviewer, None).await?[0];
        let (flag, _, fhir, _, part) = stored_row(&mut tx, id).await?;
        let n: usize = part.trim_start_matches("#component").parse()?;
        let stored = fhir["component"][n]["interpretation"][0]["coding"][0]["code"].as_str();
        assert_eq!(
            stored,
            flag.as_deref(),
            "{part}: stored fhir states {stored:?}, the row {flag:?}"
        );
        for (i, c) in fhir["component"].as_array().expect("components").iter().enumerate() {
            if i != n {
                assert_eq!(c, &sent["component"][i], "{part} changed component {i}");
            }
        }
    }
    Ok(())
}

/// A reviewer who types one bound keeps the other only when it is on the value's scale: a sent
/// bound in another unit would be stored and judged in the value's unit.
#[tokio::test]
async fn a_typed_bound_beside_a_kept_bound_in_another_unit_is_refused() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let glucose = |id: &str, range: Value| {
        json!({
            "resourceType": "Observation", "id": id, "status": "final",
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
            "code": lab_coded("2345-7"),
            "effectiveDateTime": "2026-05-12T09:00:00+02:00",
            "valueQuantity": ucum(100.0, "mg/dL", "mg/dL"),
            "referenceRange": range,
        })
    };
    let other = glucose(
        "synthetic-mmol-range",
        json!([{"low": ucum(3.9, "mmol/L", "mmol/L"), "high": ucum(5.5, "mmol/L", "mmol/L")}]),
    );
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "mmol", "urn:labnorte", &other).await?;
    let refused = review::accept(&mut tx, held[0].id, reviewer, Some(&json!({"ref_low": "1"}))).await;
    assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
    let both = review::accept(
        &mut tx,
        held[0].id,
        reviewer,
        Some(&json!({"ref_low": "70", "ref_high": "99"})),
    )
    .await?;
    assert_eq!(both.len(), 1);

    let same = glucose(
        "synthetic-mgdl-range",
        json!([{"low": ucum(70.0, "mg/dL", "mg/dL"), "high": ucum(100.0, "mg/dL", "mg/dL")}]),
    );
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "mgdl", "urn:labnorte", &same).await?;
    let kept = review::accept(&mut tx, held[0].id, reviewer, Some(&json!({"ref_low": "60"}))).await?;
    assert_eq!(kept.len(), 1);
    Ok(())
}

/// A reviewer's unit correction of a received value is the unit rederive reads, not the code the
/// source sent with the value.
#[tokio::test]
async fn a_reviewed_unit_survives_rederive() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let sent = json!({
        "resourceType": "Observation", "id": "synthetic-unit", "status": "final",
        "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
        "code": lab_coded("2345-7"),
        "effectiveDateTime": "2026-05-12T09:00:00+02:00",
        "valueQuantity": ucum(5.5, "mg/dL", "mg/dL"),
    });
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "unit", "urn:labnorte", &sent).await?;
    let edit = json!({"printed_unit": "mmol/L", "unit_ucum": "mmol/L"});
    let id = review::accept(&mut tx, held[0].id, reviewer, Some(&edit)).await?[0];
    let (_, unit, fhir, as_sent, _) = stored_row(&mut tx, id).await?;
    assert_eq!(unit.as_deref(), Some("mmol/L"));
    assert_eq!(fhir["valueQuantity"]["code"], "mmol/L");
    assert_eq!(as_sent, sent);
    stale_flag(&mut tx, id).await?;
    assert!(ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await? >= 1);
    let successor = current_successor(&mut tx, id).await?;
    let (_, unit, fhir, _, _) = stored_row(&mut tx, successor).await?;
    assert_eq!(
        unit.as_deref(),
        Some("mmol/L"),
        "rederive went back to the unit the source sent"
    );
    assert_eq!(fhir["valueQuantity"]["code"], "mmol/L");
    Ok(())
}

/// Accept every row of `items` as it stands: each stored row by the part its value came from.
async fn accept_panel(
    conn: &mut PgConnection,
    items: Vec<ReviewItem>,
    reviewer: Uuid,
) -> anyhow::Result<BTreeMap<String, Uuid>> {
    let mut rows = BTreeMap::new();
    for item in items {
        let id = review::accept(&mut *conn, item.id, reviewer, None).await?[0];
        let (_, _, _, _, part) = stored_row(&mut *conn, id).await?;
        rows.insert(part, id);
    }
    Ok(rows)
}

/// A panel row is judged on its own component's unit: never on the UCUM code another component
/// sent, whether its own component sent a display unit only or shares its LOINC with the other.
/// Accepted and rederived alike.
#[tokio::test]
async fn a_panel_row_reads_the_unit_of_its_own_component() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let mgdl = json!([{"low": {"value": 70, "unit": "mg/dL"}, "high": {"value": 100, "unit": "mg/dL"}}]);
    let umol = json!([{"low": ucum(62.0, "umol/L", "umol/L"), "high": ucum(106.0, "umol/L", "umol/L")}]);
    let cases = [
        (
            "display-only",
            lab_panel(
                "synthetic-panel-display",
                vec![
                    json!({"code": lab_coded("8480-6"), "valueQuantity": ucum(120.0, "mmHg", "mm[Hg]")}),
                    json!({"code": lab_coded("2345-7"), "valueQuantity": {"value": 120, "unit": "mg/dL"},
                           "referenceRange": mgdl}),
                ],
            ),
            "mg/dL",
        ),
        (
            "same-loinc",
            lab_panel(
                "synthetic-panel-same-loinc",
                vec![
                    json!({"code": lab_coded("2160-0"), "valueQuantity": ucum(0.9, "mg/dL", "mg/dL")}),
                    json!({"code": lab_coded("2160-0"), "valueQuantity": ucum(120.0, "micromoles per liter", "umol/L"),
                           "referenceRange": umol}),
                ],
            ),
            "umol/L",
        ),
    ];
    for (case, sent, unit) in cases {
        let held = hold_reviewed_rows(&mut tx, &env, &fam, case, "urn:labnorte", &sent).await?;
        assert_eq!(held.len(), 2, "{case}");
        let rows = accept_panel(&mut tx, held, reviewer).await?;
        let id = rows["#component1"];
        let (flag, stored_unit, fhir, _, _) = stored_row(&mut tx, id).await?;
        assert_eq!(flag.as_deref(), Some("H"), "{case}: judged on another component's unit");
        assert_eq!(
            stored_unit.as_deref(),
            Some(unit),
            "{case}: stores another component's unit"
        );
        assert_eq!(
            fhir["component"][1]["valueQuantity"]["code"].as_str(),
            Some(unit),
            "{case}: {fhir}"
        );
        stale_flag(&mut tx, id).await?;
        assert!(ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await? >= 1);
        let successor = current_successor(&mut tx, id).await?;
        let (flag, stored_unit, _, _, _) = stored_row(&mut tx, successor).await?;
        assert_eq!(
            flag.as_deref(),
            Some("H"),
            "{case}: rederive judged on another component's unit"
        );
        assert_eq!(
            stored_unit.as_deref(),
            Some(unit),
            "{case}: rederive took another component's unit"
        );
    }
    Ok(())
}

async fn canonical(
    conn: &mut PgConnection,
    id: Uuid,
) -> anyhow::Result<(Option<String>, Option<Decimal>, Option<String>)> {
    Ok(
        sqlx::query_as("select unit_ucum, value_canonical, unit_canonical from observation where id = $1")
            .bind(id)
            .fetch_one(conn)
            .await?,
    )
}

/// A reviewer's unit for a value whose source sent a code we cannot read is the unit rederive keeps,
/// with the canonical value it gives.
#[tokio::test]
async fn a_reviewed_unit_over_an_unreadable_code_survives_rederive() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let sent = json!({
        "resourceType": "Observation", "id": "synthetic-unreadable", "status": "final",
        "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
        "code": lab_coded("2345-7"),
        "effectiveDateTime": "2026-05-12T09:00:00+02:00",
        "valueQuantity": ucum(5.5, "mmol/L", "not a unit"),
    });
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "unreadable", "urn:labnorte", &sent).await?;
    let edit = json!({"printed_unit": "mmol/L", "unit_ucum": "mmol/L"});
    let id = review::accept(&mut tx, held[0].id, reviewer, Some(&edit)).await?[0];
    let accepted = canonical(&mut tx, id).await?;
    assert_eq!(accepted.0.as_deref(), Some("mmol/L"));
    assert!(accepted.1.is_some(), "{accepted:?}");
    stale_flag(&mut tx, id).await?;
    assert!(ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await? >= 1);
    let successor = current_successor(&mut tx, id).await?;
    let rederived = canonical(&mut tx, successor).await?;
    assert_eq!(rederived, accepted, "rederive dropped the reviewer's unit");
    Ok(())
}

/// Issue 431: a placeholder a source sends as its unit code (`-`, `--`, `.`) is no code from the import
/// through the review to re-derivation. The result waits for a person, as one sent with no code does,
/// and its unit is the one its display gives. A row stored with the placeholder as its unit is repaired.
#[tokio::test]
async fn a_placeholder_code_is_no_code_from_import_to_rederive() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (reviewer, alex) = (fam.user("alex"), fam.profile("alex"));
    let mut day = 10;
    for code in ["-", "--", "."] {
        for (loinc, sent, unit, stored_unit, edit, value) in [
            ("6301-6", 1.1, "INR", "{INR}", None, "1.1"),
            ("2345-7", 92.0, "mg/dL", "mg/dL", Some(json!({"value_num": "95"})), "95"),
        ] {
            let case = format!("{unit} sent with the code {code}");
            let id = format!("synthetic-placeholder-{day}");
            let at = format!("2026-05-{day}T09:00:00+02:00");
            let mut bundle = lab_bundle(&id, &[(id.as_str(), loinc, 1, unit, at.as_str())])?;
            day += 1;
            bundle["entry"][1]["resource"]["valueQuantity"] = ucum(sent, unit, code);
            let bytes = serde_json::to_vec(&bundle)?;
            let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &bytes, "synthetic.json", JSON).await?;
            let s = import_fhir(&mut tx, &env.blobs, doc).await?;
            assert_eq!((s.accepted, s.queued), (0, 1), "{case}: {:?}", s.reasons);
            assert_eq!(s.reasons, reasons(&[("unit_unconvertible", 1)]), "{case}");
            let held = items(&mut tx, doc, None).await?;
            assert_eq!(
                held[0].payload["observation"]["unit_ucum"],
                json!(stored_unit),
                "{case}: held"
            );
            let expected = (
                Some(stored_unit.to_string()),
                value.parse::<Decimal>().ok(),
                Some(stored_unit.to_string()),
            );
            let row = review::accept(&mut tx, held[0].id, reviewer, edit.as_ref()).await?[0];
            assert_eq!(canonical(&mut tx, row).await?, expected, "{case}: accepted");
            // the row as an import before this rule stored it
            as_stored_before(&mut tx, "update observation set unit_ucum = '-' where id = $1", row).await?;
            assert!(ownhealth_normalize::rederive(&mut tx, Some(alex), None).await? >= 1);
            let successor = current_successor(&mut tx, row).await?;
            assert_eq!(canonical(&mut tx, successor).await?, expected, "{case}: derived again");
        }
    }
    Ok(())
}

/// Run `sql` on row `id` with the triggers that keep rows immutable bypassed: a row as an older
/// release stored it.
async fn as_stored_before(conn: &mut PgConnection, sql: &'static str, id: Uuid) -> R {
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *conn)
        .await?;
    sqlx::query(sql).bind(id).execute(&mut *conn).await?;
    sqlx::query("set local session_replication_role = origin")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

fn glucose(id: &str, value: f64, range: Value) -> Value {
    json!({
        "resourceType": "Observation", "id": id, "status": "final",
        "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
        "code": lab_coded("2345-7"),
        "effectiveDateTime": "2026-05-12T09:00:00+02:00",
        "valueQuantity": ucum(value, "mg/dL", "mg/dL"),
        "referenceRange": range,
    })
}

fn mgdl_range() -> Value {
    json!([{"low": ucum(70.0, "mg/dL", "mg/dL"), "high": ucum(100.0, "mg/dL", "mg/dL")}])
}

fn mmol_range() -> Value {
    json!([{"low": ucum(3.9, "mmol/L", "mmol/L"), "high": ucum(5.5, "mmol/L", "mmol/L")}])
}

/// A received result whose value a person corrected keeps the range its source sent, under their own
/// source: a corrected sex at birth picks it again from the resource the replaced row was sent as. A
/// range they typed stays, and so does a cleared one.
#[tokio::test]
async fn a_corrected_sex_picks_the_sent_range_for_a_value_corrected_by_hand() -> R {
    use ownhealth_core::observations::{correct_observation, get_observation_for_profile};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ingest_structured::manual::{ManualBuildIn, prepare_manual_observation};
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (reviewer, alex) = (fam.user("alex"), fam.profile("alex"));
    let range = |code: &str, high: f64| {
        json!({"high": ucum(high, "mg/dL", "mg/dL"),
            "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": code}]}]})
    };
    let mut corrected = Vec::new();
    for (id, ref_text, clear_range) in [
        ("synthetic-corrected-value", None, false),
        ("synthetic-typed-range", Some("< 90"), false),
        ("synthetic-cleared-range", None, true),
    ] {
        let mut sent = glucose(id, 60.0, json!([range("248153007", 80.0), range("248152002", 40.0)]));
        sent["code"]["text"] = json!("Glucose");
        let held = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?;
        let row = review::accept(&mut tx, held[0].id, reviewer, None).await?[0];
        let previous = get_observation_for_profile(&mut tx, alex, row)
            .await?
            .ok_or_else(|| anyhow::anyhow!("the accepted row"))?;
        let timing = previous.timing();
        let prepared = prepare_manual_observation(
            &mut tx,
            &ManualBuildIn {
                profile_id: alex,
                user_id: reviewer,
                name: &previous.printed_name,
                value: "65",
                value_cmp: None,
                unit: Some("mg/dL"),
                ref_low: None,
                ref_high: None,
                ref_text,
                timing,
                category: None,
                loinc: None,
                value_code: None,
                previous: Some(&previous),
                reproductive_facts: true,
                clear_range,
            },
        )
        .await?;
        let src = SrcRef::New(SrcIn::manual(Some(reviewer)));
        let saved = correct_observation(
            &mut tx,
            &previous,
            prepared.observation,
            &src,
            "corrected",
            reviewer,
            &timing,
        )
        .await?;
        corrected.push(saved.id);
    }
    let mut seen = Vec::new();
    for sex in ["male", "female", "male"] {
        sqlx::query("update profile set sex_at_birth = $2 where id = $1")
            .bind(alex)
            .bind(sex)
            .execute(&mut *tx)
            .await?;
        ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
        for id in &corrected {
            let row = current_of(&mut tx, *id).await?.0;
            let (flag, _, high, _) = bounds(&mut tx, row).await?;
            seen.push((flag, high));
        }
    }
    let n = Some("N".to_string());
    let (typed, cleared) = ((n.clone(), Some(90.0)), (None, None));
    let expected = [
        (n.clone(), Some(80.0)),
        typed.clone(),
        cleared.clone(),
        (Some("H".to_string()), Some(40.0)),
        typed.clone(),
        cleared.clone(),
        (n, Some(80.0)),
        typed,
        cleared,
    ];
    assert_eq!(seen, expected);
    Ok(())
}

#[tokio::test]
async fn recheck_does_not_restore_a_cleared_fhir_unit() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let sent = glucose("synthetic-cleared-unit", 90.0, json!([]));
    let mut held = hold_reviewed_rows(&mut tx, &env, &fam, "cleared-unit", "urn:labnorte", &sent).await?;
    let permission = ownhealth_core::access::effective_permission(
        &mut tx,
        &ownhealth_core::access::Principal::session(fam.user("alex"), fam.household_id),
        fam.profile("alex"),
    )
    .await?;
    let item = &mut held[0];
    for cleared in [false, true] {
        if cleared {
            let obs = &mut item.payload["observation"];
            obs["printed_unit"] = Value::Null;
            obs["unit_ucum"] = Value::Null;
            obs["ref_basis"]["unit_cleared"] = json!(true);
        }
        let result = ownhealth_ingest_structured::fhir::recheck_observation(&mut tx, item, &permission).await?;
        let reasons = result["reasons"].as_array().expect("reasons");
        assert_eq!(reasons.contains(&json!("unit_dimension_mismatch")), cleared, "{result}");
    }
    Ok(())
}

async fn bounds(
    conn: &mut PgConnection,
    id: Uuid,
) -> anyhow::Result<(Option<String>, Option<f64>, Option<f64>, Value)> {
    let (flag, low, high, basis): (Option<String>, Option<f64>, Option<f64>, Option<Value>) = sqlx::query_as(
        "select interpretation, ref_low::float8, ref_high::float8, ref_basis from observation where id = $1",
    )
    .bind(id)
    .fetch_one(conn)
    .await?;
    Ok((flag, low, high, basis.unwrap_or(Value::Null)))
}

/// A row stored before migration 1804 has no `source_fhir`, and an edit accepted then rewrote its
/// `fhir`: rederive stores as sent the resource its accepted review item holds, never the edited
/// one, and none when no evidence holds it.
#[tokio::test]
async fn a_legacy_edited_row_never_stores_its_edit_as_sent() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let edit = json!({"value_num": "130"});
    let mut stored = Vec::new();
    for id in ["synthetic-legacy-reviewed", "synthetic-legacy-unknown"] {
        let sent = glucose(id, 120.0, mgdl_range());
        let held = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?;
        let row = review::accept(&mut tx, held[0].id, reviewer, Some(&edit)).await?[0];
        // as an older release stored it: the edited resource in `fhir`, nothing as sent, no basis
        as_stored_before(
            &mut tx,
            "update observation set source_fhir = null, ref_basis = null where id = $1",
            row,
        )
        .await?;
        let (_, _, fhir, _, _) = stored_row(&mut tx, row).await?;
        assert_eq!(fhir["valueQuantity"]["value"].as_f64(), Some(130.0), "{fhir}");
        stale_flag(&mut tx, row).await?;
        stored.push((sent, held[0].id, row));
    }
    // the second row's accept left no evidence: its review item names no row
    sqlx::query("update review_item set result_ids = '{}' where id = $1")
        .bind(stored[1].1)
        .execute(&mut *tx)
        .await?;
    assert!(ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await? >= 2);
    let reviewed = current_successor(&mut tx, stored[0].2).await?;
    let (_, _, fhir, as_sent, _) = stored_row(&mut tx, reviewed).await?;
    assert_eq!(as_sent, stored[0].0, "the edited resource was stored as sent");
    assert_eq!(fhir["valueQuantity"]["value"].as_f64(), Some(130.0), "{fhir}");
    let unknown = current_successor(&mut tx, stored[1].2).await?;
    let (_, _, _, as_sent, _) = stored_row(&mut tx, unknown).await?;
    assert_eq!(as_sent, Value::Null, "a resource of unknown origin was stored as sent");
    Ok(())
}

/// A reviewer who sends both bounds types both, also one sent unchanged: neither is kept from the
/// received range, so neither is checked against the received range's unit.
#[tokio::test]
async fn a_bound_sent_unchanged_beside_a_new_one_is_typed() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let sent = glucose("synthetic-resent-bound", 100.0, mmol_range());
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "resent", "urn:labnorte", &sent).await?;
    let edit = json!({"ref_low": "3.9", "ref_high": "99"});
    let id = review::accept(&mut tx, held[0].id, reviewer, Some(&edit)).await?[0];
    let (flag, low, high, basis) = bounds(&mut tx, id).await?;
    assert_eq!((low, high), (Some(3.9), Some(99.0)));
    assert_eq!(basis["source"], "typed", "{basis}");
    assert_eq!(flag.as_deref(), Some("H"));
    Ok(())
}

/// An item queued before its range's basis was stored keeps a bound beside a typed one only in the
/// unit its source sent that bound with: a bound sent in another unit, or one no sent range has, is
/// refused, as for an item queued now.
#[tokio::test]
async fn a_kept_bound_of_an_item_queued_without_a_basis_is_read_in_its_sent_unit() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let queued_before = |item: Uuid| {
        sqlx::query("update review_item set payload = payload #- '{observation,ref_basis}' where id = $1").bind(item)
    };
    let other = glucose("synthetic-legacy-mmol", 100.0, mmol_range());
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "legacy-mmol", "urn:labnorte", &other).await?;
    queued_before(held[0].id).execute(&mut *tx).await?;
    let refused = review::accept(&mut tx, held[0].id, reviewer, Some(&json!({"ref_low": "1"}))).await;
    assert!(
        matches!(&refused, Err(Error::Invalid(m)) if m.contains("mmol/L")),
        "{refused:?}"
    );

    let same = glucose("synthetic-legacy-mgdl", 100.0, mgdl_range());
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "legacy-mgdl", "urn:labnorte", &same).await?;
    queued_before(held[0].id).execute(&mut *tx).await?;
    let kept = review::accept(&mut tx, held[0].id, reviewer, Some(&json!({"ref_low": "60"}))).await?;
    let (_, low, high, _) = bounds(&mut tx, kept[0]).await?;
    assert_eq!((low, high), (Some(60.0), Some(100.0)));

    // an empty scope says no more than none
    for (id, applies) in [
        ("synthetic-legacy-unknown-bound", Value::Null),
        ("synthetic-legacy-empty-scope", json!({})),
    ] {
        let unknown = glucose(id, 100.0, mgdl_range());
        let held = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &unknown).await?;
        queued_before(held[0].id).execute(&mut *tx).await?;
        sqlx::query(
            "update review_item set payload = jsonb_set(jsonb_set(payload, '{observation,ref_high}', '\"90\"'), \
             '{observation,ref_applies}', $2) where id = $1",
        )
        .bind(held[0].id)
        .bind(&applies)
        .execute(&mut *tx)
        .await?;
        let refused = review::accept(&mut tx, held[0].id, reviewer, Some(&json!({"ref_low": "60"}))).await;
        assert!(
            matches!(&refused, Err(Error::Invalid(m)) if m.contains("cannot be told")),
            "{id}: {refused:?}"
        );
    }
    Ok(())
}

/// A range a source sent for an age is picked again when a reviewer moves the row's date, as the
/// import picks it on that date; bounds the reviewer typed stay theirs.
#[tokio::test]
async fn a_moved_date_picks_the_sent_range_for_the_age_on_it() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    sqlx::query("update profile set birth_date = '2010-01-15' where id = $1")
        .bind(fam.profile("alex"))
        .execute(&mut *tx)
        .await?;
    let years = |n: i64| json!({"value": n, "unit": "years", "system": "http://unitsofmeasure.org", "code": "a"});
    let by_age = json!([
        {"high": ucum(40.0, "mg/dL", "mg/dL"), "age": {"low": years(0), "high": years(17)}},
        {"high": ucum(80.0, "mg/dL", "mg/dL"), "age": {"low": years(18), "high": years(120)}},
    ]);
    let moved = json!({"effective_at": "2029-05-12T09:00:00+02:00"});
    let mut stored = Vec::new();
    for (id, typed) in [("synthetic-by-age", false), ("synthetic-by-age-typed", true)] {
        let sent = glucose(id, 60.0, by_age.clone());
        let held = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?;
        let queued = held[0].payload["observation"]["ref_high"]
            .as_str()
            .map(str::parse::<f64>);
        assert_eq!(queued, Some(Ok(40.0)), "{}", held[0].payload);
        let mut edit = moved.clone();
        if typed {
            edit["ref_high"] = json!("50");
        }
        let row = review::accept(&mut tx, held[0].id, reviewer, Some(&edit)).await?[0];
        stored.push(bounds(&mut tx, row).await?);
    }
    let (flag, low, high, basis) = &stored[0];
    assert_eq!((*low, *high), (None, Some(80.0)), "the pediatric range stayed: {basis}");
    assert_eq!(flag.as_deref(), Some("N"));
    assert_eq!(basis["source"], "received", "{basis}");
    let (flag, _, high, basis) = &stored[1];
    assert_eq!(*high, Some(50.0), "the typed bound was replaced");
    assert_eq!(basis["source"], "typed", "{basis}");
    assert_eq!(flag.as_deref(), Some("H"));
    Ok(())
}

/// Issue 518: a range a source sent for a sex is picked again when the profile's sex at birth is
/// corrected, as a fresh import picks it: the other range, none when only the first sex has one, and
/// the first again once the correction is undone.
#[tokio::test]
async fn a_corrected_sex_picks_the_sent_range_for_it() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (reviewer, alex) = (fam.user("alex"), fam.profile("alex"));
    let range = |code: &str, high: f64| {
        json!({"high": ucum(high, "mg/dL", "mg/dL"),
            "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": code}]}]})
    };
    let (male, female) = (range("248153007", 80.0), range("248152002", 40.0));
    for (id, ranges, corrected) in [
        ("synthetic-by-sex", json!([male, female]), (Some("H"), Some(40.0))),
        ("synthetic-male-only", json!([male]), (None, None)),
        // a range for pregnancy beside it is not one she is judged on: none is recorded
        (
            "synthetic-male-and-pregnancy",
            json!([male, range("77386006", 50.0)]),
            (None, None),
        ),
    ] {
        let sent = glucose(id, 60.0, ranges);
        let held = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?;
        let mut row = review::accept(&mut tx, held[0].id, reviewer, None).await?[0];
        let first = bounds(&mut tx, row).await?;
        assert_eq!((first.0.as_deref(), first.2), (Some("N"), Some(80.0)), "{id}");
        for (sex, expected) in [("female", corrected), ("male", (Some("N"), Some(80.0)))] {
            sqlx::query("update profile set sex_at_birth = $2 where id = $1")
                .bind(alex)
                .bind(sex)
                .execute(&mut *tx)
                .await?;
            ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
            row = current_of(&mut tx, row).await?.0;
            let (flag, _, high, basis) = bounds(&mut tx, row).await?;
            assert_eq!((flag.as_deref(), high), expected, "{id} as {sex}: {basis}");
            assert_eq!(basis["source"], "received", "{id} as {sex}: {basis}");
        }
    }
    Ok(())
}

/// Issue 518: a row an older release stored has no basis, so it does not say whether a reviewer typed
/// its bounds. Its range is picked again for a corrected sex only when its bounds are ones its source
/// sent. Typed bounds stay, and so does a sent range when the profile's sex is not known, also on a
/// later pass, when the first one gave the row a basis.
#[tokio::test]
async fn a_corrected_sex_keeps_bounds_a_legacy_row_may_not_have_been_sent() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (reviewer, alex) = (fam.user("alex"), fam.profile("alex"));
    let range = |code: &str, high: f64| {
        json!({"high": ucum(high, "mg/dL", "mg/dL"),
            "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": code}]}]})
    };
    let ranges = json!([range("248153007", 80.0), range("248152002", 40.0)]);
    for (id, typed, sex, expected) in [
        ("synthetic-legacy-sent", None, Some("female"), 40.0),
        ("synthetic-legacy-typed", Some("70"), Some("female"), 70.0),
        ("synthetic-legacy-unknown-sex", None, None, 80.0),
    ] {
        sqlx::query("update profile set sex_at_birth = 'male' where id = $1")
            .bind(alex)
            .execute(&mut *tx)
            .await?;
        let sent = glucose(id, 60.0, ranges.clone());
        let held = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?;
        let edit = typed.map(|high| json!({"ref_high": high}));
        let row = review::accept(&mut tx, held[0].id, reviewer, edit.as_ref()).await?[0];
        as_stored_before(&mut tx, "update observation set ref_basis = null where id = $1", row).await?;
        sqlx::query("update profile set sex_at_birth = $2 where id = $1")
            .bind(alex)
            .bind(sex)
            .execute(&mut *tx)
            .await?;
        for pass in ["first", "second"] {
            // a stale flag, so that each pass stores the row again
            let now = current_of(&mut tx, row).await?.0;
            stale_flag(&mut tx, now).await?;
            ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
            let again = current_of(&mut tx, row).await?.0;
            let (_, _, high, basis) = bounds(&mut tx, again).await?;
            assert_eq!(high, Some(expected), "{id} on the {pass} pass: {basis}");
        }
    }
    Ok(())
}

/// Issue 518: only a fact the stored range needs keeps it when the profile lacks it. A sex corrected
/// with no birth date recorded picks the range for it, also beside one sent for an age; a sex that is
/// no longer known keeps the range it picked, also beside a general one and one for pregnancy. A
/// range for everyone never stays for a sex another range with its limits needs.
#[tokio::test]
async fn a_range_stays_only_when_the_fact_it_was_picked_by_is_unknown() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (reviewer, alex) = (fam.user("alex"), fam.profile("alex"));
    let range = |code: &str, high: f64| {
        json!({"high": ucum(high, "mg/dL", "mg/dL"),
            "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": code}]}]})
    };
    let (male, female) = (range("248153007", 80.0), range("248152002", 40.0));
    let child = json!({"high": ucum(50.0, "mg/dL", "mg/dL"), "age": {"high": ucum(12.0, "a", "a")}});
    let general = |high: f64| json!({"high": ucum(high, "mg/dL", "mg/dL")});
    let born: Option<chrono::NaiveDate> = sqlx::query_scalar("select birth_date from profile where id = $1")
        .bind(alex)
        .fetch_one(&mut *tx)
        .await?;
    for (id, ranges, first, then, expected) in [
        (
            "synthetic-sex-beside-age",
            json!([male, female, child]),
            Some("male"),
            (Some("female"), None),
            40.0,
        ),
        (
            "synthetic-sex-unknown",
            json!([male, general(100.0), range("77386006", 50.0)]),
            Some("male"),
            (None, None),
            80.0,
        ),
        // the general range has the same limits as the one for a sex that was never known
        (
            "synthetic-general-as-male",
            json!([male, general(80.0), child]),
            None,
            (None, chrono::NaiveDate::from_ymd_opt(2020, 5, 12)),
            50.0,
        ),
    ] {
        let profile = |sex: Option<&'static str>, born: Option<chrono::NaiveDate>| {
            sqlx::query("update profile set sex_at_birth = $2, birth_date = $3 where id = $1")
                .bind(alex)
                .bind(sex)
                .bind(born)
        };
        profile(first, born).execute(&mut *tx).await?;
        let sent = glucose(id, 60.0, ranges);
        let held = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?;
        let row = review::accept(&mut tx, held[0].id, reviewer, None).await?[0];
        assert_eq!(bounds(&mut tx, row).await?.2, Some(80.0), "{id} as imported");
        profile(then.0, then.1).execute(&mut *tx).await?;
        ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
        let now = current_of(&mut tx, row).await?.0;
        let (_, _, high, basis) = bounds(&mut tx, now).await?;
        assert_eq!(high, Some(expected), "{id}: {basis}");
    }
    Ok(())
}

/// Issue 518: a recorded pregnancy never keeps a range for the other sex when the source sent none
/// for pregnancy: nothing marks that result unjudged, so the stale range would judge it.
#[tokio::test]
async fn a_corrected_sex_clears_the_only_sent_range_also_in_a_pregnancy() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (reviewer, alex) = (fam.user("alex"), fam.profile("alex"));
    let set_sex = |sex: &'static str| {
        sqlx::query("update profile set sex_at_birth = $2 where id = $1")
            .bind(alex)
            .bind(sex)
    };
    set_sex("male").execute(&mut *tx).await?;
    let male_only = json!([{"high": ucum(80.0, "mg/dL", "mg/dL"),
        "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": "248153007"}]}]}]);
    let sent = glucose("synthetic-male-only-pregnant", 60.0, male_only);
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "male-only-pregnant", "urn:labnorte", &sent).await?;
    let row = review::accept(&mut tx, held[0].id, reviewer, None).await?[0];
    let first = bounds(&mut tx, row).await?;
    assert_eq!((first.0.as_deref(), first.2), (Some("N"), Some(80.0)));
    set_sex("female").execute(&mut *tx).await?;
    record_pregnancy(&mut tx, &fam).await?;
    ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
    let current = current_of(&mut tx, row).await?.0;
    let (flag, low, high, basis) = bounds(&mut tx, current).await?;
    assert_eq!((flag, low, high), (None, None, None), "{basis}");
    Ok(())
}

/// Issue 518: a range sent beside one for pregnancy is not picked again over bounds that are not its
/// source's: those a reviewer typed on a row an older release stored with no basis, and those cleared
/// with the range kept as evidence only. Nor on a later pass, when the first one gave the row a basis.
#[tokio::test]
async fn a_range_sent_beside_one_for_pregnancy_never_replaces_what_a_reviewer_left() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (reviewer, alex) = (fam.user("alex"), fam.profile("alex"));
    let range = |code: &str, high: f64| {
        json!({"high": ucum(high, "mg/dL", "mg/dL"),
            "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": code}]}]})
    };
    let ranges = json!([range("248153007", 80.0), range("77386006", 50.0)]);
    for (id, typed, stored, expected) in [
        (
            "synthetic-legacy-typed-beside",
            Some("70"),
            "update observation set ref_basis = null where id = $1",
            Some(70.0),
        ),
        (
            "synthetic-evidence-beside",
            None,
            "update observation set ref_high = null, ref_applies = null, interpretation = null, \
             ref_basis = jsonb_set(ref_basis, '{inactive}', 'true') where id = $1",
            None,
        ),
    ] {
        let sent = glucose(id, 60.0, ranges.clone());
        let held = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?;
        let edit = typed.map(|high| json!({"ref_high": high}));
        let row = review::accept(&mut tx, held[0].id, reviewer, edit.as_ref()).await?[0];
        as_stored_before(&mut tx, stored, row).await?;
        for pass in ["first", "second"] {
            // a stale flag, so that each pass stores the row again
            let now = current_of(&mut tx, row).await?.0;
            stale_flag(&mut tx, now).await?;
            ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
            let again = current_of(&mut tx, row).await?.0;
            assert_ne!(again, now, "{id}: the {pass} pass stored nothing");
            let (_, _, high, basis) = bounds(&mut tx, again).await?;
            assert_eq!(high, expected, "{id} on the {pass} pass: {basis}");
        }
    }
    Ok(())
}

/// Two ranges for everyone with the same numbers in units on two scales disagree: the order they
/// are sent in never decides the judgment.
#[tokio::test]
async fn equally_applicable_ranges_in_two_units_judge_nothing() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let mgdl = json!({"low": ucum(70.0, "mg/dL", "mg/dL"), "high": ucum(100.0, "mg/dL", "mg/dL")});
    let mmol = json!({"low": ucum(70.0, "mmol/L", "mmol/L"), "high": ucum(100.0, "mmol/L", "mmol/L")});
    let mut flags = Vec::new();
    for (id, ranges) in [
        ("synthetic-tie-mgdl-first", json!([mgdl, mmol])),
        ("synthetic-tie-mmol-first", json!([mmol, mgdl])),
    ] {
        let sent = glucose(id, 120.0, ranges);
        let held = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?;
        let row = review::accept(&mut tx, held[0].id, reviewer, None).await?[0];
        let (flag, low, high, _) = bounds(&mut tx, row).await?;
        flags.push((id, flag, low, high));
    }
    for (id, flag, low, high) in &flags {
        assert_eq!(
            (flag, low, high),
            (&None, &None, &None),
            "{id} was judged on one of two ranges"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_valid_loinc_outside_the_cut_needs_review() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut bundle = ferritin_bundle("Ferritin", "ng/mL")?;
    bundle["entry"][1]["resource"]["code"]["coding"][0]["code"] = json!("99999-5");
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        bundle.to_string().as_bytes(),
        "vendor.json",
        JSON,
    )
    .await?;
    let result = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((result.accepted, result.queued), (0, 1));
    let held = items(&mut tx, doc, Some("candidate_row")).await?;
    assert_eq!(held[0].reasons, vec!["loinc_unknown".to_string()]);
    let row = &held[0].payload["observation"];
    assert_ne!(row["alias_group"], "ferritin");
    assert_eq!(row["loinc"], "99999-5");
    assert_eq!(row["fhir"]["code"]["coding"][0]["code"], "99999-5");
    Ok(())
}

/// A code sent under the UCUM system is evidence: it is read as any unit is read, and only the
/// canonical code is stored. A valid code in another spelling (`mg/dl`, `mmol/l`) and a lab's own
/// spelling the normalizer reads (`bil/L`, `K/uL`) all import at once, never as sent.
#[tokio::test]
async fn a_received_ucum_code_is_stored_as_its_canonical_code() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let at = "2026-06-02T09:00:00+02:00";
    let bundle = lab_bundle(
        "cbc-1",
        &[
            ("wbc", "6690-2", 6, "bil/L", at),
            ("plt", "777-3", 250, "K/uL", at),
            ("neut", "751-8", 4, "10*9/L", at),
            ("glu", "2345-7", 95, "mg/dl", at),
            ("na", "2951-2", 140, "mmol/l", at),
        ],
    )?;
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        bundle.to_string().as_bytes(),
        "cbc.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (5, 0), "{:?}", s.reasons);
    assert!(!s.reasons.contains_key("unit_unconvertible"), "{:?}", s.reasons);
    let mut got: Vec<(Option<String>, Option<String>)> = obs(&mut tx, p)
        .await?
        .into_iter()
        .map(|o| (o.loinc, o.unit_ucum))
        .collect();
    got.sort();
    let want: Vec<(Option<String>, Option<String>)> = [
        ("2345-7", "mg/dL"),
        ("2951-2", "mmol/L"),
        ("6690-2", "10*9/L"),
        ("751-8", "10*9/L"),
        ("777-3", "10*3/uL"),
    ]
    .iter()
    .map(|(l, u)| (Some(l.to_string()), Some(u.to_string())))
    .collect();
    assert_eq!(got, want);
    Ok(())
}

/// A valid UCUM code outside our parser's subset stays as received: US weights, heights and
/// temperatures coded `[lb_av]`, `[in_i]`, `Cel` and `[degF]` import and keep their code, as on main.
#[tokio::test]
async fn a_valid_ucum_code_our_parser_does_not_know_still_imports() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let at = "2026-06-02T09:00:00+02:00";
    let bundle = lab_bundle(
        "vitals-1",
        &[
            ("temp-c", "8310-5", 37, "Cel", at),
            ("temp-f", "8310-5", 99, "[degF]", "2026-06-03T09:00:00+02:00"),
            ("weight", "29463-7", 176, "[lb_av]", at),
            ("height", "8302-2", 70, "[in_i]", at),
        ],
    )?;
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        bundle.to_string().as_bytes(),
        "vitals.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (4, 0), "{:?}", s.reasons);
    let mut units: Vec<Option<String>> = obs(&mut tx, p).await?.into_iter().map(|o| o.unit_ucum).collect();
    units.sort();
    let want = ["Cel", "[degF]", "[in_i]", "[lb_av]"].map(|u| Some(u.to_string()));
    assert_eq!(units, want);
    Ok(())
}

/// A result coded `bil/L` but displayed in `/uL` is read on its code at import, and re-derivation
/// reads the code the same way: the row is stored in `10*9/L` and replay changes nothing.
#[tokio::test]
async fn rederive_reads_a_received_code_as_the_import_did() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let mut bundle = lab_bundle("wbc-1", &[("wbc", "6690-2", 6, "bil/L", "2026-06-02T09:00:00+02:00")])?;
    bundle["entry"][1]["resource"]["valueQuantity"]["unit"] = json!("/uL");
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        bundle.to_string().as_bytes(),
        "wbc.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (1, 0), "{:?}", s.reasons);
    let before = obs(&mut tx, p).await?;
    assert_eq!(before.len(), 1);
    assert_eq!(
        (before[0].unit_ucum.as_deref(), before[0].value_canonical),
        (Some("10*9/L"), Some(Decimal::from(6))),
        "{before:?}"
    );
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(p), None).await?, 0);
    let after = obs(&mut tx, p).await?;
    assert_eq!(after.len(), 1);
    assert_eq!(
        (after[0].id, after[0].unit_ucum.as_deref(), after[0].value_canonical),
        (before[0].id, Some("10*9/L"), Some(Decimal::from(6)))
    );
    Ok(())
}

/// A row stored before the import read its code keeps `K/uL` in `unit_ucum`. That is the same unit
/// as `10*3/uL`, so re-derivation finds nothing to change.
#[tokio::test]
async fn rederive_leaves_a_row_stored_with_the_code_as_sent() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let bundle = lab_bundle("plt-1", &[("plt", "777-3", 250, "K/uL", "2026-06-02T09:00:00+02:00")])?;
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        bundle.to_string().as_bytes(),
        "plt.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (1, 0), "{:?}", s.reasons);
    // the row as the importer stored it before it read received codes
    sqlx::query("alter table observation disable trigger user")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update observation set unit_ucum = 'K/uL' where profile_id = $1")
        .bind(p)
        .execute(&mut *tx)
        .await?;
    sqlx::query("alter table observation enable trigger user")
        .execute(&mut *tx)
        .await?;
    let before = obs(&mut tx, p).await?;
    assert_eq!(before[0].unit_ucum.as_deref(), Some("K/uL"));
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(p), None).await?, 0);
    let after = obs(&mut tx, p).await?;
    assert_eq!(after.len(), 1);
    assert_eq!(
        (after[0].id, after[0].unit_ucum.as_deref(), after[0].value_canonical),
        (before[0].id, Some("K/uL"), before[0].value_canonical)
    );
    Ok(())
}

/// A received code that is valid UCUM keeps its own meaning through import and re-derivation:
/// `uS`, `mS` and `S` are conductances, never the microseconds, milliseconds and seconds a printed
/// unit would be read as.
#[tokio::test]
async fn a_siemens_code_keeps_its_meaning_through_import_and_rederive() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let bundle = lab_bundle(
        "conductance-1",
        &[
            ("c1", "99999-5", 5, "uS", "2026-06-02T09:00:00+02:00"),
            ("c2", "99999-5", 6, "mS", "2026-06-03T09:00:00+02:00"),
            ("c3", "99999-5", 7, "S", "2026-06-04T09:00:00+02:00"),
        ],
    )?;
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        bundle.to_string().as_bytes(),
        "conductance.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (3, 0), "{:?}", s.reasons);
    let mut stored: Vec<Option<String>> = obs(&mut tx, p).await?.into_iter().map(|o| o.unit_ucum).collect();
    stored.sort();
    let want = ["S", "mS", "uS"].map(|u| Some(u.to_string()));
    assert_eq!(stored, want, "imported with the code as sent");
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(p), None).await?, 0);
    let mut after: Vec<Option<String>> = obs(&mut tx, p).await?.into_iter().map(|o| o.unit_ucum).collect();
    after.sort();
    assert_eq!(after, want, "re-derivation keeps the code");
    Ok(())
}

/// `m/uL` is valid UCUM for metres per microlitre. A printed `m/uL` means millions per microlitre,
/// but a received code keeps its own meaning: a red cell count coded `m/uL` cannot convert, so it
/// waits in review and is never stored as millions per microlitre, at import or after re-derivation.
#[tokio::test]
async fn a_metre_code_on_a_cell_count_waits_in_review() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let bundle = lab_bundle("rbc-1", &[("rbc", "789-8", 5, "m/uL", "2026-06-02T09:00:00+02:00")])?;
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        bundle.to_string().as_bytes(),
        "rbc.json",
        JSON,
    )
    .await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!((s.accepted, s.queued), (0, 1), "{:?}", s.reasons);
    assert!(s.reasons.contains_key("unit_unconvertible"), "{:?}", s.reasons);
    let held = items(&mut tx, doc, Some("candidate_row")).await?;
    let row = &held[0].payload["observation"];
    assert_eq!(row["unit_ucum"], "m/uL", "{row}");
    assert!(row["value_canonical"].is_null(), "{row}");
    // a person who accepts it anyway keeps the code; re-derivation never reads it as millions
    review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;
    ownhealth_normalize::rederive(&mut tx, Some(p), None).await?;
    let after = obs(&mut tx, p).await?;
    assert_eq!(after.len(), 1);
    assert_eq!(
        (after[0].unit_ucum.as_deref(), after[0].value_canonical),
        (Some("m/uL"), None),
        "{after:?}"
    );
    Ok(())
}

/// A lab bundle for alex: one Observation per `(id, loinc, value, unit, effectiveDateTime)`.
fn lab_bundle(bundle_id: &str, results: &[(&str, &str, u32, &str, &str)]) -> anyhow::Result<Value> {
    let ips: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let patient = ips["entry"]
        .as_array()
        .and_then(|e| e.iter().find(|x| x["resource"]["resourceType"] == "Patient"))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("patient"))?;
    let mut entries = vec![patient];
    for (id, loinc, value, unit, at) in results {
        entries.push(json!({"resource": {
            "resourceType": "Observation",
            "id": id,
            "status": "final",
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
            "code": {"coding": [{"system": "http://loinc.org", "code": loinc}]},
            "subject": {"reference": "Patient/alex-rivera"},
            "effectiveDateTime": at,
            "valueQuantity": {"value": value, "unit": unit, "system": "http://unitsofmeasure.org", "code": unit},
        }}));
    }
    Ok(json!({"resourceType": "Bundle", "id": bundle_id, "type": "collection", "entry": entries}))
}

/// core-data-06 through the real import: a timed FHIR result keeps its exact time, whether it is
/// accepted at once or after review. Two draws on one day are then two collections: the evening
/// glucose is no duplicate of the morning one and never completes the morning insulin.
#[tokio::test]
async fn timed_fhir_results_on_one_day_stay_two_collections() -> R {
    const GLUCOSE: &str = "2345-7";
    const INSULIN: &str = "20448-7";
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let import = async |tx: &mut PgConnection, name: &str, bundle: Value| -> anyhow::Result<_> {
        let doc = store_doc(
            &mut *tx,
            &env.blobs,
            &fam,
            "alex",
            bundle.to_string().as_bytes(),
            name,
            JSON,
        )
        .await?;
        Ok((doc, import_fhir(&mut *tx, &env.blobs, doc).await?))
    };
    // one bundle: insulin drawn in the morning, glucose in the evening
    let morning_and_evening = lab_bundle(
        "draws-1",
        &[
            ("insulin-am", INSULIN, 9, "u[IU]/mL", "2026-06-02T08:00:00+02:00"),
            ("glucose-pm", GLUCOSE, 180, "mg/dL", "2026-06-02T18:00:00+02:00"),
        ],
    )?;
    let (_, s) = import(&mut *tx, "draws-1.json", morning_and_evening).await?;
    assert_eq!((s.accepted, s.queued), (2, 0), "{:?}", s.reasons);
    // another bundle: the same glucose value drawn that morning
    let morning = lab_bundle(
        "draws-2",
        &[("glucose-am", GLUCOSE, 180, "mg/dL", "2026-06-02T08:00:00+02:00")],
    )?;
    let (_, s) = import(&mut *tx, "draws-2.json", morning).await?;
    assert_eq!((s.accepted, s.queued), (1, 0), "{:?}", s.reasons);
    // the evening glucose again from a third source: a duplicate a person accepts
    let again = lab_bundle(
        "draws-3",
        &[("glucose-pm-copy", GLUCOSE, 180, "mg/dL", "2026-06-02T18:00:00+02:00")],
    )?;
    let (doc, s) = import(&mut *tx, "draws-3.json", again).await?;
    assert_eq!((s.accepted, s.queued), (0, 1), "{:?}", s.reasons);
    let held = items(&mut tx, doc, Some("candidate_row")).await?;
    assert_eq!(held[0].payload["effective_precision"], "exact");
    review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;

    let stored: Vec<(String, String, Option<i16>, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "select alias_group, effective_precision, effective_offset_minutes, effective_at from observation \
         where profile_id = $1 order by alias_group, effective_at, recorded_at",
    )
    .bind(p)
    .fetch_all(&mut *tx)
    .await?;
    assert_eq!(stored.len(), 4, "{stored:?}");
    assert!(
        stored
            .iter()
            .all(|(_, precision, offset, _)| precision == "exact" && *offset == Some(120)),
        "{stored:?}"
    );
    // each collection keeps its instant, the reviewed evening copy included
    let instants: Vec<(&str, String)> = stored
        .iter()
        .map(|(group, _, _, at)| (group.as_str(), at.to_rfc3339()))
        .collect();
    let utc = |t: &str| format!("2026-06-02T{t}:00+00:00");
    assert_eq!(
        instants,
        vec![
            ("glucose", utc("06:00")),
            ("glucose", utc("16:00")),
            ("glucose", utc("16:00")),
            ("insulin", utc("06:00")),
        ],
        "{stored:?}"
    );
    let as_of = chrono::NaiveDate::from_ymd_opt(2026, 7, 1).ok_or_else(|| anyhow::anyhow!("date"))?;
    let calc = ownhealth_rules::calc::document(&mut tx, p, as_of).await?;
    let homa: Vec<&Value> = calc["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["id"] == "homa_ir")
        .collect();
    // the morning insulin and the evening glucose are two draws: never one HOMA-IR value
    assert!(!homa.is_empty(), "HOMA-IR is not in the calculator output: {calc}");
    assert!(
        homa.iter()
            .all(|h| h["status"] == "refused" && h["reason_code"] == "inputs_not_same_draw"),
        "{homa:?}"
    );
    Ok(())
}

/// Our generic restriction names no category, so only a relative may carry it as a known mark. A lab
/// Observation whose only privacy tag is `restricted` is a tag this version cannot place: it waits for
/// a person and never lands as an unlabelled lab that a `read:labs` reader without `read:sensitive`
/// could list (#328 review round 14). The same Observation without the tag lands, as a control.
#[tokio::test]
async fn a_lab_carrying_only_the_relative_restriction_is_held_not_stored_unlabelled() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let mut docs = Vec::new();
    for (restricted, name) in [(true, "restricted.json"), (false, "plain.json")] {
        let mut bundle = ferritin_bundle("Ferritin", "ng/mL")?;
        bundle["id"] = json!(format!("vendor-{name}"));
        bundle["entry"][1]["resource"]["id"] = json!(format!("ferritin-{name}"));
        if restricted {
            bundle["entry"][1]["resource"]["meta"] = json!({"tag": [{"system": ownhealth_core::family::SENSITIVITY_TAG, "code": ownhealth_core::family::RESTRICTED}]});
        }
        let doc = store_doc(
            &mut tx,
            &env.blobs,
            &fam,
            "alex",
            bundle.to_string().as_bytes(),
            name,
            JSON,
        )
        .await?;
        import_fhir(&mut tx, &env.blobs, doc).await?;
        docs.push(doc);
    }
    let landed: Vec<Option<Uuid>> = obs(&mut tx, p)
        .await?
        .into_iter()
        .filter(|o| o.loinc.as_deref() == Some("2276-4"))
        .map(|o| o.document_id)
        .collect();
    assert_eq!(landed, vec![Some(docs[1])], "only the untagged lab lands");
    let held = items(&mut tx, docs[0], Some("fhir_unmapped")).await?;
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].payload["resource_type"], "Observation", "{held:?}");
    assert!(items(&mut tx, docs[1], Some("fhir_unmapped")).await?.is_empty());
    Ok(())
}

/// Issue 432: a glucose range sent for everyone beside one for pregnancy (`appliesTo` SNOMED
/// pregnant), on a woman's profile.
fn glucose_with_pregnancy_range(id: &str, value: f64) -> Value {
    glucose(
        id,
        value,
        json!([
            {"low": ucum(70.0, "mg/dL", "mg/dL"), "high": ucum(100.0, "mg/dL", "mg/dL"),
             "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": "248152002"}]}]},
            {"high": ucum(92.0, "mg/dL", "mg/dL"),
             "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": "77386006"}],
                            "text": "Pregnancy"}]},
        ]),
    )
}

async fn record_pregnancy(conn: &mut PgConnection, fam: &ownhealth_core::demo::Family) -> anyhow::Result<Uuid> {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let raw = json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"});
    let written = log::add(
        conn,
        kinds::PREGNANCY_EPISODE,
        fam.profile("alex"),
        raw.as_object().expect("object"),
        &[],
        &SrcRef::New(SrcIn::manual(Some(fam.user("alex")))),
        &WriteOptions::new("person", true),
    )
    .await?;
    Ok(written.id)
}

async fn current_of(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<(Uuid, Option<String>, Vec<String>, Value)> {
    let row: (Uuid, Option<String>, Vec<String>, Option<Value>) = sqlx::query_as(
        "with recursive chain(id) as (select $1::uuid union all \
           select o.id from observation o join chain c on o.supersedes = c.id) \
         select o.id, o.interpretation, o.sensitivity, o.ref_basis from observation o join chain c on o.id = c.id \
         where o.status = 'current'",
    )
    .bind(id)
    .fetch_one(conn)
    .await?;
    Ok((row.0, row.1, row.2, row.3.unwrap_or(Value::Null)))
}

/// Issue 432 through the importer: a range sent for pregnancy is read as one, so with no pregnancy
/// recorded the general range judges and the assumption is said and stored. Recording a pregnancy
/// queues nothing and changes no stored row (issue 517).
#[tokio::test]
async fn a_sent_pregnancy_range_is_stored_as_assumed_not_pregnant_whatever_is_recorded() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(fam.profile("alex"))
        .execute(&mut *tx)
        .await?;
    let sent = glucose_with_pregnancy_range("synthetic-pregnancy-range", 95.0);
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "pregnancy-range", "urn:labnorte", &sent).await?;
    let checks = held[0].payload["checks"].as_array().cloned().unwrap_or_default();
    assert!(
        checks
            .iter()
            .any(|c| c["reason"] == "assumed_not_pregnant" && c["ok"] == true),
        "{checks:?}"
    );
    let row = review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?[0];
    let (flag, low, high, basis) = bounds(&mut tx, row).await?;
    assert_eq!(
        (flag.as_deref(), low, high),
        (Some("N"), Some(70.0), Some(100.0)),
        "{basis}"
    );
    assert_eq!(basis["assumed_not_pregnant"], true, "{basis}");
    assert_eq!(basis["pregnancy_range_sent"], true, "{basis}");

    let jobs_before: i64 = sqlx::query_scalar("select count(*) from job where kind = 'normalize.rederive'")
        .fetch_one(&mut *tx)
        .await?;
    record_pregnancy(&mut tx, &fam).await?;
    let jobs_after: i64 = sqlx::query_scalar("select count(*) from job where kind = 'normalize.rederive'")
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(jobs_after, jobs_before, "recording a pregnancy queued a re-derivation");

    assert_eq!(
        ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await?,
        0
    );
    let (now, _, _, _) = current_of(&mut tx, row).await?;
    assert_eq!(now, row, "the pregnancy gave the result a new id");
    Ok(())
}

/// Issue 432: a range sent only for people who are not pregnant (its SNOMED code, or its text) keeps
/// that restriction. A result a recorded pregnancy covers is stored as one with none is: judged,
/// with the assumption said and the bit that a reader is shown it by (issue 517).
#[tokio::test]
async fn a_range_for_people_who_are_not_pregnant_says_what_it_assumed() -> R {
    use ownhealth_core::health_log::{self as log, kinds};
    let env = Env::new().await?;
    for (tag, applies) in [
        (
            "code",
            json!({"coding": [{"system": "http://snomed.info/sct", "code": "60001007"}]}),
        ),
        ("text", json!({"text": "Not pregnant"})),
    ] {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let alex = fam.profile("alex");
        sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
            .bind(alex)
            .execute(&mut *tx)
            .await?;
        let episode = record_pregnancy(&mut tx, &fam).await?;
        let sent = glucose(
            &format!("synthetic-not-pregnant-{tag}"),
            95.0,
            json!([{"low": ucum(70.0, "mg/dL", "mg/dL"), "high": ucum(100.0, "mg/dL", "mg/dL"),
                    "appliesTo": [applies]}]),
        );
        let held = hold_reviewed_rows(
            &mut tx,
            &env,
            &fam,
            &format!("not-pregnant-{tag}"),
            "urn:labnorte",
            &sent,
        )
        .await?;
        let row = review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?[0];
        let (flag, low, high, basis) = bounds(&mut tx, row).await?;
        assert_eq!(
            (flag.as_deref(), low, high),
            (Some("N"), Some(70.0), Some(100.0)),
            "{tag}: {basis}"
        );
        assert_eq!(basis["assumed_not_pregnant"], true, "{tag}: {basis}");
        // the bit that hides the judgement from a reader without read:sensitive, pregnant or not
        assert_eq!(basis["pregnancy_range_sent"], true, "{tag}: {basis}");

        log::retract(&mut tx, kinds::PREGNANCY_EPISODE, alex, episode, "synthetic").await?;
        assert_eq!(
            ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?,
            0,
            "{tag}"
        );
    }
    Ok(())
}

/// Issue 432: a range sent as text only for people who are not pregnant keeps that restriction on
/// the stored row and in its resource, so an export read back does not judge a recorded pregnancy.
#[tokio::test]
async fn a_text_only_range_for_people_who_are_not_pregnant_keeps_saying_so() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(alex)
        .execute(&mut *tx)
        .await?;
    let sent = glucose(
        "synthetic-not-pregnant-words",
        95.0,
        json!([{"text": "70 - 100 mg/dL",
                "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": "60001007"}]}]}]),
    );
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "not-pregnant-words", "urn:labnorte", &sent).await?;
    let row = review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?[0];
    let (flag, applies, code): (Option<String>, Option<Value>, Option<String>) = sqlx::query_as(
        "select interpretation, ref_applies, fhir #>> '{referenceRange,0,appliesTo,0,coding,0,code}' \
         from observation where id = $1",
    )
    .bind(row)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(flag.as_deref(), Some("N"));
    assert_eq!(applies, Some(json!({"pregnancy": false})));
    assert_eq!(code.as_deref(), Some("60001007"));
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?, 0);
    Ok(())
}

/// Issue 432: a general range on another scale than the value judges nothing, so a result sent with
/// it beside a range for pregnancy says no assumption, at import and after a re-derivation.
#[tokio::test]
async fn a_range_that_cannot_judge_the_value_assumes_nothing_about_a_pregnancy() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(fam.profile("alex"))
        .execute(&mut *tx)
        .await?;
    let sent = glucose(
        "synthetic-pregnancy-scale",
        95.0,
        json!([
            {"low": ucum(3.9, "mmol/L", "mmol/L"), "high": ucum(5.5, "mmol/L", "mmol/L")},
            {"high": ucum(5.1, "mmol/L", "mmol/L"),
             "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": "77386006"}]}]},
        ]),
    );
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "pregnancy-scale", "urn:labnorte", &sent).await?;
    let checks = held[0].payload["checks"].as_array().cloned().unwrap_or_default();
    assert!(
        !checks.iter().any(|c| c["reason"] == "assumed_not_pregnant"),
        "an assumption with no judgement: {checks:?}"
    );
    let row = review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?[0];
    ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await?;
    let (_, flag, _, basis) = current_of(&mut tx, row).await?;
    assert_eq!(flag, None, "{basis}");
    assert_eq!(basis.get("assumed_not_pregnant"), None, "{basis}");
    assert_eq!(basis["pregnancy_range_sent"], true, "{basis}");
    Ok(())
}

/// Issue 517: a bundle that sends a pregnancy with a result stores the result as if it sent none:
/// accepted, judged on the general range, with the assumption said. The pregnancy is recorded too.
#[tokio::test]
async fn a_pregnancy_in_the_bundle_changes_no_stored_result() -> R {
    use ownhealth_core::health_log::RECORD_KIND_SYSTEM;
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(fam.profile("alex"))
        .execute(&mut *tx)
        .await?;
    let pregnancy = json!({"resourceType": "EpisodeOfCare", "id": "synthetic-preg-order", "status": "active",
        "type": [{"coding": [{"system": RECORD_KIND_SYSTEM, "code": "pregnancy_episode"}]}],
        "period": {"start": "2026-03-01"}, "patient": {"reference": "Patient/alex-rivera"}});
    let mut patient = ips_resource("alex-rivera")?;
    patient["identifier"] = json!([{"system": "urn:labnorte", "value": "synthetic-alex"}]);
    let bundle = json!({
        "resourceType": "Bundle", "id": "pregnancy-order", "type": "collection",
        "entry": [{"resource": patient},
                  {"resource": glucose_with_pregnancy_range("synthetic-pregnancy-order", 95.0)},
                  {"resource": pregnancy}],
    });
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &serde_json::to_vec(&bundle)?,
        "order.json",
        JSON,
    )
    .await?;
    let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
    let current: i64 =
        sqlx::query_scalar("select count(*) from pregnancy_episode where profile_id = $1 and status = 'current'")
            .bind(fam.profile("alex"))
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(current, 1, "the bundle's pregnancy was recorded: {summary:?}");
    let stored: Vec<(Option<String>, Option<bool>, Vec<String>)> = sqlx::query_as(
        "select interpretation, (ref_basis->>'assumed_not_pregnant')::boolean, sensitivity \
         from observation where document_id = $1 and status = 'current'",
    )
    .bind(doc)
    .fetch_all(&mut *tx)
    .await?;
    assert_eq!(stored, [(Some("N".to_string()), Some(true), Vec::new())], "{summary:?}");
    Ok(())
}

/// Issues 432 and 517: a result stored before the importer read pregnancy ranges has no mark that its
/// resource sent one, or no basis at all. A re-derivation reads the resource again and stores the
/// mark a reader is shown the result by, whether or not a pregnancy is recorded.
#[tokio::test]
async fn a_result_stored_before_pregnancy_ranges_were_read_learns_that_one_was_sent() -> R {
    let env = Env::new().await?;
    for (tag, stored_basis) in [
        ("mark", "ref_basis - 'pregnancy_range_sent' - 'assumed_not_pregnant'"),
        ("basis", "null"),
    ] {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let alex = fam.profile("alex");
        sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
            .bind(alex)
            .execute(&mut *tx)
            .await?;
        let sent = glucose_with_pregnancy_range(&format!("synthetic-pregnancy-legacy-{tag}"), 95.0);
        let held = hold_reviewed_rows(
            &mut tx,
            &env,
            &fam,
            &format!("pregnancy-legacy-{tag}"),
            "urn:labnorte",
            &sent,
        )
        .await?;
        let row = review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?[0];
        // as an earlier version stored it (rows are immutable: bypass the trigger)
        sqlx::query("set local session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update observation set ref_basis = {stored_basis} where id = $1"
        )))
        .bind(row)
        .execute(&mut *tx)
        .await?;
        sqlx::query("set local session_replication_role = origin")
            .execute(&mut *tx)
            .await?;
        assert_eq!(
            ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?,
            1,
            "{tag}"
        );
        let (now, flag, _, basis) = current_of(&mut tx, row).await?;
        assert_ne!(now, row, "{tag}: the row was re-derived");
        assert_eq!(flag.as_deref(), Some("N"), "{tag}: {basis}");
        assert_eq!(basis["pregnancy_range_sent"], true, "{tag}: {basis}");
        assert_eq!(basis["assumed_not_pregnant"], true, "{tag}: {basis}");
        assert_eq!(
            ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?,
            0,
            "{tag}: a second pass changes nothing"
        );
    }
    Ok(())
}

#[tokio::test]
async fn diastolic_file_imports_keep_the_reported_time_gaps() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let start = chrono::DateTime::parse_from_rfc3339("2026-02-01T09:00:00Z")?;
    for (index, (first, second, seconds)) in [
        (77, 83, 3 * 3600 + 50 * 60),
        (77, 79, 16 * 3600 + 46 * 60),
        (89, 78, 4 * 60),
        (81, 86, 23 * 3600 + 52 * 60),
        (92, 100, 53),
    ]
    .into_iter()
    .enumerate()
    {
        let at = start + chrono::Duration::days(index as i64 * 3);
        for (side, value, delta) in [(0, first, 0), (1, second, seconds)] {
            let id = format!("diastolic-{index}-{side}");
            let time = (at + chrono::Duration::seconds(delta)).to_rfc3339();
            let bundle = lab_bundle(&id, &[(&id, "8462-4", value, "mm[Hg]", &time)])?;
            let doc = store_doc(
                &mut tx,
                &env.blobs,
                &fam,
                "alex",
                &serde_json::to_vec(&bundle)?,
                &id,
                JSON,
            )
            .await?;
            let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
            assert_eq!((summary.accepted, summary.queued), (1, 0), "{id}: {summary:?}");
        }
    }
    assert_eq!(obs(&mut tx, fam.profile("alex")).await?.len(), 10);
    Ok(())
}

/// UTC is a real offset. Equal local clock times do not make two FHIR instants equal.
#[tokio::test]
async fn fhir_exact_times_compare_by_instant_including_utc() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    for (stored, incoming, value, reason) in [
        ("2026-02-01T09:00:00Z", "2026-02-01T09:00:00+01:00", 83, None),
        ("2026-02-01T09:00:00+01:00", "2026-02-01T09:00:00+00:00", 83, None),
        (
            "2026-02-01T09:00:00Z",
            "2026-02-01T10:00:00+01:00",
            83,
            Some("conflict"),
        ),
        (
            "2026-02-01T09:00:00Z",
            "2026-02-01T10:00:00+01:00",
            77,
            Some("duplicate"),
        ),
        ("2026-02-01T09:00:00Z", "2026-02-01T09:00:53Z", 77, None),
        ("2026-11-01T01:30:00-04:00", "2026-11-01T01:30:00-05:00", 83, None),
    ] {
        let mut sp = sqlx::Connection::begin(&mut *tx).await?;
        for (id, at, number) in [("first", stored, 77), ("second", incoming, value)] {
            let bundle = lab_bundle(id, &[(id, "8462-4", number, "mm[Hg]", at)])?;
            let doc = store_doc(
                &mut sp,
                &env.blobs,
                &fam,
                "alex",
                &serde_json::to_vec(&bundle)?,
                id,
                JSON,
            )
            .await?;
            let summary = import_fhir(&mut sp, &env.blobs, doc).await?;
            let expected = if id == "first" { None } else { reason };
            assert_eq!(
                summary.queued,
                i64::from(expected.is_some()),
                "{stored} / {incoming}: {summary:?}"
            );
            if let Some(reason) = expected {
                assert!(summary.reasons.contains_key(reason), "{summary:?}");
            }
        }
        sp.rollback().await?;
    }
    Ok(())
}

#[tokio::test]
async fn fhir_uncertain_times_and_implausible_pressures_still_wait() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    for case in ["date", "issued", "invalid", "missing", "implausible", "legacy"] {
        let mut sp = sqlx::Connection::begin(&mut *tx).await?;
        let at = "2026-02-01T09:00:00Z";
        let first = lab_bundle("first", &[("first", "8462-4", 77, "mm[Hg]", at)])?;
        let doc = store_doc(
            &mut sp,
            &env.blobs,
            &fam,
            "alex",
            &serde_json::to_vec(&first)?,
            "first",
            JSON,
        )
        .await?;
        if case == "legacy" {
            // A pre-timing record is inserted through the store, with its real source preserved.
            let source = ownhealth_core::provenance::SrcIn {
                profile_id: Some(fam.profile("alex")),
                document_id: Some(doc),
                import_ref: Some("first/Observation/first".into()),
                ..ownhealth_core::provenance::SrcIn::new("fhir_import")
            };
            let row = ownhealth_normalize::normalize_row(
                &mut sp,
                &ownhealth_normalize::RowIn {
                    profile_id: fam.profile("alex"),
                    printed_name: "8462-4",
                    printed_value: "77",
                    printed_unit: Some("mm[Hg]"),
                    printed_range: None,
                    printed_flag: None,
                    timing: ownhealth_core::observations::EffectiveTiming::new(
                        chrono::DateTime::parse_from_rfc3339(at)?,
                        ownhealth_core::observations::EffectivePrecision::Unspecified,
                    ),
                    lang: "en",
                    specimen: None,
                    provider: None,
                    loinc: Some("8462-4"),
                    method: None,
                    document_id: Some(doc),
                },
            )
            .await?;
            ownhealth_core::observations::commit_observation(
                &mut sp,
                &row.observation,
                &ownhealth_core::provenance::SrcRef::New(source),
                ownhealth_core::observations::CommitOptions::new("import"),
            )
            .await?;
        } else {
            let summary = import_fhir(&mut sp, &env.blobs, doc).await?;
            assert_eq!(summary.accepted, 1, "{summary:?}");
        }
        let number = if case == "implausible" { 1 } else { 83 };
        let mut bundle = lab_bundle(
            "second",
            &[("second", "8462-4", number, "mm[Hg]", "2026-02-01T10:00:00Z")],
        )?;
        let resource = &mut bundle["entry"][1]["resource"];
        if case == "date" {
            resource["effectiveDateTime"] = json!("2026-02-01");
        }
        if case == "issued" || case == "invalid" || case == "missing" {
            resource
                .as_object_mut()
                .expect("Observation object")
                .shift_remove("effectiveDateTime");
            if case != "missing" {
                resource["issued"] = json!("2026-02-01T10:00:00Z");
            }
            if case == "invalid" {
                resource["effectiveDateTime"] = json!("bad-time");
            }
        }
        let doc = store_doc(
            &mut sp,
            &env.blobs,
            &fam,
            "alex",
            &serde_json::to_vec(&bundle)?,
            "second",
            JSON,
        )
        .await?;
        let summary = import_fhir(&mut sp, &env.blobs, doc).await?;
        assert_eq!(summary.queued, 1, "{case}: {summary:?}");
        assert!(
            summary.reasons.contains_key(if case == "implausible" {
                "implausible"
            } else if case == "missing" {
                "date_invalid"
            } else {
                "conflict"
            }),
            "{case}: {summary:?}"
        );
        sp.rollback().await?;
    }
    Ok(())
}

async fn import_diastolic(
    conn: &mut PgConnection,
    env: &Env,
    fam: &ownhealth_core::demo::Family,
    id: &str,
    at: &str,
    value: u32,
) -> anyhow::Result<ownhealth_core::ingest::ImportSummary> {
    let bundle = lab_bundle(id, &[(id, "8462-4", value, "mm[Hg]", at)])?;
    let doc = store_doc(conn, &env.blobs, fam, "alex", &serde_json::to_vec(&bundle)?, id, JSON).await?;
    Ok(import_fhir(conn, &env.blobs, doc).await?)
}

/// Correct only the value of a stored reading, keeping its time, as the correction screen does. The
/// readings in `others` are other measurements: no duplicate or conflict check may name one.
async fn correct_value(
    conn: &mut PgConnection,
    fam: &ownhealth_core::demo::Family,
    id: Uuid,
    value: &str,
    others: &[Uuid],
) -> R {
    use ownhealth_core::observations::{correct_observation, get_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let old = get_observation(&mut *conn, id).await?.expect("the stored reading");
    let row = ownhealth_normalize::RowIn {
        profile_id: old.profile_id,
        printed_name: &old.printed_name,
        printed_value: value,
        printed_unit: old.printed_unit.as_deref(),
        printed_range: old.printed_ref_range.as_deref(),
        printed_flag: None,
        timing: old.timing(),
        lang: "en",
        specimen: old.specimen.as_deref(),
        provider: None,
        loinc: old.loinc.as_deref(),
        method: old.method.as_deref(),
        document_id: old.document_id,
    };
    let fixed = ownhealth_normalize::normalize_correction(&mut *conn, &row, &old, None).await?;
    // a correction is always checked against the row it replaces too; only the others matter here
    let held: Vec<_> = fixed
        .checks
        .iter()
        .filter(|c| !c.ok && ["conflict", "duplicate"].contains(&c.name.as_str()))
        .filter(|c| {
            let detail = c.detail.as_deref().unwrap_or_default();
            others.iter().any(|other| detail.contains(&other.to_string()))
        })
        .collect();
    assert!(held.is_empty(), "the correction is held: {held:?}");
    let user = fam.user("alex");
    let src = SrcRef::New(SrcIn::manual(Some(user)));
    correct_observation(&mut *conn, &old, fixed.observation, &src, "typo", user, &old.timing()).await?;
    Ok(())
}

/// A value-only correction keeps a FHIR reading's instant, and its FHIR timing with it (#433): a
/// reading at the same wall-clock time but another instant stays a separate measurement, whether
/// it arrives after the correction or was already stored when the correction is made. The corrected
/// reading is stored at +00:00, where a reading of another source also matches by wall clock; the
/// other reading is an hour earlier, so a conflict with it is the one a check names first.
#[tokio::test]
async fn a_value_only_correction_keeps_the_fhir_instant_for_the_duplicate_check() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let diastolic = |rows: Vec<Obs>| {
        rows.into_iter()
            .filter(|o| o.loinc.as_deref() == Some("8462-4"))
            .collect::<Vec<_>>()
    };
    for corrected_first in [true, false] {
        let mut sp = sqlx::Connection::begin(&mut *tx).await?;
        let first = import_diastolic(&mut sp, &env, &fam, "first", "2026-02-01T09:00:00Z", 77).await?;
        assert_eq!((first.accepted, first.queued), (1, 0), "{first:?}");
        let stored = diastolic(obs(&mut sp, fam.profile("alex")).await?);
        if corrected_first {
            correct_value(&mut sp, &fam, stored[0].id, "78", &[]).await?;
        }
        let second = import_diastolic(&mut sp, &env, &fam, "second", "2026-02-01T09:00:00+01:00", 83).await?;
        assert_eq!(
            (second.accepted, second.queued),
            (1, 0),
            "corrected first: {corrected_first}: {second:?}"
        );
        if !corrected_first {
            let others: Vec<Uuid> = diastolic(obs(&mut sp, fam.profile("alex")).await?)
                .into_iter()
                .map(|o| o.id)
                .filter(|id| *id != stored[0].id)
                .collect();
            assert_eq!(others.len(), 1, "{others:?}");
            correct_value(&mut sp, &fam, stored[0].id, "78", &others).await?;
        }
        sp.rollback().await?;
    }
    Ok(())
}

/// Issue 532: `resource` as release 1.0.6 left it: a review item queued with the first range it sent,
/// whoever that is for, in no checked unit, and the row a person accepted it into, with `now` as its
/// limits and text. Neither says where its limits came from.
async fn stored_by_1_0_6(
    conn: &mut PgConnection,
    env: &Env,
    fam: &ownhealth_core::demo::Family,
    resource: &Value,
    now: Option<(Option<f64>, Option<f64>)>,
) -> anyhow::Result<Uuid> {
    let id = resource["id"].as_str().unwrap_or_default();
    let held = hold_reviewed_rows(conn, env, fam, id, "urn:labnorte", resource).await?;
    let row = review::accept(conn, held[0].id, fam.user("alex"), None).await?[0];
    let first = &resource["referenceRange"][0];
    let end = |key: &str| first[key]["value"].as_f64();
    let sent = (end("low"), end("high"));
    let (low, high) = now.unwrap_or(sent);
    let text = |(low, high): (Option<f64>, Option<f64>)| match (low, high) {
        (Some(low), Some(high)) => Some(format!("{low} - {high}")),
        (None, Some(high)) => Some(format!("< {high}")),
        (Some(low), None) => Some(format!("> {low}")),
        (None, None) => None,
    };
    let flag = resource["valueQuantity"]["value"].as_f64().and_then(|value| {
        (low.is_some() || high.is_some()).then(|| {
            if low.is_some_and(|low| value < low) {
                "L"
            } else if high.is_some_and(|high| value > high) {
                "H"
            } else {
                "N"
            }
        })
    });
    let flag = flag.or(resource["interpretation"][0]["coding"][0]["code"].as_str());
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "update observation set source_fhir = null, ref_basis = null, ref_applies = null, ref_low = $2::float8::numeric, \
         ref_high = $3::float8::numeric, printed_ref_range = $4, interpretation = $5, \
         derivation_version = 'norm-0.1.4+t00000000' where id = $1",
    )
    .bind(row)
    .bind(low)
    .bind(high)
    .bind(text((low, high)))
    .bind(flag)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "update review_item set payload = jsonb_set(payload, '{observation}', (payload->'observation') - 'ref_basis' \
         - 'ref_applies' || jsonb_build_object('ref_low', $2::text, 'ref_high', $3::text, 'printed_ref_range', $4::text)) \
         where id = $1",
    )
    .bind(held[0].id)
    .bind(sent.0.map(|v| v.to_string()))
    .bind(sent.1.map(|v| v.to_string()))
    .bind(text(sent))
    .execute(&mut *conn)
    .await?;
    sqlx::query("set local session_replication_role = origin")
        .execute(&mut *conn)
        .await?;
    Ok(row)
}

fn sex_range(code: &str, high: f64) -> Value {
    json!({"high": ucum(high, "mg/dL", "mg/dL"),
        "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": code}]}]})
}

const FOR_MEN: &str = "248153007";
const FOR_WOMEN: &str = "248152002";

/// The flag, the limits and whether they are evidence only, after re-deriving with `sex` twice: the
/// second pass reads what the first one stored, and must say the same.
async fn judged_as(
    conn: &mut PgConnection,
    profile: Uuid,
    row: Uuid,
    sex: Option<&str>,
) -> anyhow::Result<(Option<String>, Option<f64>, Option<f64>, bool)> {
    sqlx::query("update profile set sex_at_birth = $2 where id = $1")
        .bind(profile)
        .bind(sex)
        .execute(&mut *conn)
        .await?;
    let mut passes = Vec::new();
    for _ in 0..2 {
        ownhealth_normalize::rederive(conn, Some(profile), None).await?;
        let now = current_of(conn, row).await?.0;
        let (flag, low, high, basis) = bounds(conn, now).await?;
        passes.push((flag, low, high, basis["unfit"] == true));
    }
    assert_eq!(passes[0], passes[1], "a second pass changes the answer for {sex:?}");
    Ok(passes.remove(0))
}

/// Issue 532, case 1: limits a reviewer removed before a row said so never come back, whether its
/// review item still tells or not. A row the import stored on its own is not one of them: it gets the
/// range for the person.
#[tokio::test]
async fn limits_a_reviewer_removed_before_an_upgrade_never_come_back() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let removed = Some((None, None));
    for (id, change, expected) in [
        ("synthetic-removed", None, (None, None, None, false)),
        (
            "synthetic-removed-no-record",
            Some("update review_item set result_ids = '{}' where $1 = any(result_ids)"),
            (None, None, None, false),
        ),
        (
            "synthetic-stored-by-the-import",
            Some("update observation set accepted_by = 'import' where id = $1"),
            (Some("H".to_string()), None, Some(50.0), false),
        ),
    ] {
        let ranges = json!([sex_range(FOR_MEN, 80.0), sex_range(FOR_WOMEN, 50.0)]);
        let row = stored_by_1_0_6(&mut tx, &env, &fam, &glucose(id, 60.0, ranges), removed).await?;
        if let Some(sql) = change {
            as_stored_before(&mut tx, sql, row).await?;
        }
        for pass in ["first", "second", "third"] {
            let now = current_of(&mut tx, row).await?.0;
            // the first pass after an upgrade can find nothing else to change on the row
            if pass != "first" || expected.0.is_some() {
                stale_flag(&mut tx, now).await?;
            }
            sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
                .bind(alex)
                .execute(&mut *tx)
                .await?;
            ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
            let again = current_of(&mut tx, row).await?.0;
            let (flag, low, high, basis) = bounds(&mut tx, again).await?;
            // the import's own row needs the first pass to learn what its source sent
            if pass != "first" || expected.0.is_none() {
                assert_eq!(
                    (flag, low, high, basis["unfit"] == true),
                    expected,
                    "{id} on the {pass} pass: {basis}"
                );
                assert_eq!(
                    basis["inactive"] == true,
                    expected.0.is_none(),
                    "{id} on the {pass} pass says its limits were removed: {basis}"
                );
            }
        }
    }
    Ok(())
}

/// Issue 532, case 1 for a value a person corrected later: the older row that replaced the received one
/// has no limits and no word on why, so none is picked for it on any pass.
#[tokio::test]
async fn limits_removed_from_a_corrected_older_result_never_come_back() -> R {
    use ownhealth_core::observations::{correct_observation, get_observation_for_profile};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ingest_structured::manual::{ManualBuildIn, prepare_manual_observation};
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let ranges = json!([sex_range(FOR_MEN, 80.0), sex_range(FOR_WOMEN, 50.0)]);
    let mut sent = glucose("synthetic-corrected-removed", 60.0, ranges);
    sent["code"]["text"] = json!("Glucose");
    let row = stored_by_1_0_6(&mut tx, &env, &fam, &sent, Some((None, None))).await?;
    let previous = get_observation_for_profile(&mut tx, alex, row)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the accepted row"))?;
    let timing = previous.timing();
    let prepared = prepare_manual_observation(
        &mut tx,
        &ManualBuildIn {
            profile_id: alex,
            user_id: fam.user("alex"),
            name: &previous.printed_name,
            value: "65",
            value_cmp: None,
            unit: Some("mg/dL"),
            ref_low: None,
            ref_high: None,
            ref_text: None,
            timing,
            category: None,
            loinc: None,
            value_code: None,
            previous: Some(&previous),
            reproductive_facts: true,
            clear_range: false,
        },
    )
    .await?;
    let src = SrcRef::New(SrcIn::manual(Some(fam.user("alex"))));
    let user = fam.user("alex");
    let row = correct_observation(
        &mut tx,
        &previous,
        prepared.observation,
        &src,
        "corrected",
        user,
        &timing,
    )
    .await?
    .id;
    // as 1.0.6 stored it
    as_stored_before(&mut tx, "update observation set ref_basis = null where id = $1", row).await?;
    assert_eq!(bounds(&mut tx, row).await?, (None, None, None, Value::Null));
    for pass in ["first", "second", "third"] {
        let now = current_of(&mut tx, row).await?.0;
        stale_flag(&mut tx, now).await?;
        ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
        let again = current_of(&mut tx, row).await?.0;
        let (flag, low, high, basis) = bounds(&mut tx, again).await?;
        assert_eq!((flag, low, high), (None, None, None), "{pass} pass: {basis}");
    }
    Ok(())
}

/// Issue 532, case 1 for a range sent as text alone: a value corrected in an older release keeps that text and
/// has no limits, which is no removal, so it still judges. A row that lost its text, or the limits it was sent
/// with, had its range removed.
#[tokio::test]
async fn a_text_only_range_of_a_corrected_older_result_still_judges() -> R {
    use ownhealth_core::observations::{correct_observation, get_observation_for_profile};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ingest_structured::manual::{ManualBuildIn, prepare_manual_observation};
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let text = json!([{"text": "< 100"}]);
    let limits = json!([{"high": ucum(100.0, "mg/dL", "mg/dL"), "text": "< 100"}]);
    for (id, range, corrected_to, flag) in [
        (
            "synthetic-text-kept",
            &text,
            "update observation set source_fhir = null, ref_basis = null, ref_low = null, ref_high = null, \
             printed_ref_range = '< 100' where id = $1",
            Some("H"),
        ),
        (
            "synthetic-text-removed",
            &text,
            "update observation set source_fhir = null, ref_basis = null, ref_low = null, ref_high = null, \
             printed_ref_range = null where id = $1",
            None,
        ),
        (
            "synthetic-limits-removed",
            &limits,
            "update observation set source_fhir = null, ref_basis = null, ref_low = null, ref_high = null, \
             printed_ref_range = '< 100' where id = $1",
            None,
        ),
    ] {
        let mut sent = glucose(id, 120.0, range.clone());
        sent["code"]["text"] = json!("Glucose");
        let held = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?;
        let received = review::accept(&mut tx, held[0].id, user, None).await?[0];
        // as an older release's import stored it
        as_stored_before(
            &mut tx,
            "update observation set source_fhir = null, ref_basis = null, accepted_by = 'import' where id = $1",
            received,
        )
        .await?;
        let (_, low, high, _) = bounds(&mut tx, received).await?;
        assert_eq!((low, high.is_some()), (None, range == &limits), "{id}: the limits sent");
        let previous = get_observation_for_profile(&mut tx, alex, received)
            .await?
            .ok_or_else(|| anyhow::anyhow!("the received row"))?;
        let timing = previous.timing();
        let prepared = prepare_manual_observation(
            &mut tx,
            &ManualBuildIn {
                profile_id: alex,
                user_id: user,
                name: &previous.printed_name,
                value: "125",
                value_cmp: None,
                unit: Some("mg/dL"),
                ref_low: None,
                ref_high: None,
                ref_text: None,
                timing,
                category: None,
                loinc: None,
                value_code: None,
                previous: Some(&previous),
                reproductive_facts: true,
                clear_range: false,
            },
        )
        .await?;
        let src = SrcRef::New(SrcIn::manual(Some(user)));
        let new = prepared.observation;
        let row = correct_observation(&mut tx, &previous, new, &src, "corrected", user, &timing)
            .await?
            .id;
        as_stored_before(&mut tx, corrected_to, row).await?;
        for pass in ["first", "second"] {
            let now = current_of(&mut tx, row).await?.0;
            stale_flag(&mut tx, now).await?;
            ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
            let again = current_of(&mut tx, row).await?.0;
            let (now, _, _, basis) = bounds(&mut tx, again).await?;
            assert_eq!(now.as_deref(), flag, "{id} on the {pass} pass: {basis}");
            assert_eq!(
                basis["inactive"] == true,
                flag.is_none(),
                "{id} on the {pass} pass: {basis}"
            );
        }
    }
    Ok(())
}

/// Issue 532, case 2: a low in mmol/L beside a high in mg/dL is no range. An older release stored the
/// two numbers as one: they stay, and judge nothing, with or without a range for pregnancy beside them.
#[tokio::test]
async fn older_limits_on_two_scales_stay_and_judge_nothing() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let mixed = json!({"low": ucum(3.9, "mmol/L", "mmol/L"), "high": ucum(100.0, "mg/dL", "mg/dL")});
    for (id, ranges) in [
        ("synthetic-two-scales", json!([mixed])),
        (
            "synthetic-two-scales-pregnancy",
            json!([mixed, sex_range("77386006", 95.0)]),
        ),
    ] {
        let row = stored_by_1_0_6(&mut tx, &env, &fam, &glucose(id, 120.0, ranges), None).await?;
        assert_eq!(
            bounds(&mut tx, row).await?.0.as_deref(),
            Some("H"),
            "{id} as 1.0.6 judged it"
        );
        let now = judged_as(&mut tx, alex, row, Some("male")).await?;
        assert_eq!(now, (None, Some(3.9), Some(100.0), true), "{id}");
    }
    Ok(())
}

/// Issue 532, case 3: the first range an older release took is for a sex the person is not, and none
/// that fits was sent. It stays and judges nothing until the profile says otherwise; an unknown sex
/// rules nothing out. A range that does fit takes its place, and limits a person typed stay and judge.
#[tokio::test]
async fn older_limits_for_another_sex_judge_nothing_until_the_profile_fits() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let flag = |code: &str| Some(code.to_string());

    let only_men = |id: &str| glucose(id, 95.0, json!([sex_range(FOR_MEN, 80.0)]));
    let row = stored_by_1_0_6(&mut tx, &env, &fam, &only_men("synthetic-only-men"), None).await?;
    for (sex, expected) in [
        ("female", (None, None, Some(80.0), true)),
        ("male", (flag("H"), None, Some(80.0), false)),
    ] {
        assert_eq!(judged_as(&mut tx, alex, row, Some(sex)).await?, expected, "{sex}");
    }
    // a man's result now, with its source stored: corrected once more it is read as a new one is
    assert_eq!(judged_as(&mut tx, alex, row, Some("female")).await?.0, None);
    assert_eq!(judged_as(&mut tx, alex, row, Some("male")).await?.0, flag("H"));
    let row = stored_by_1_0_6(&mut tx, &env, &fam, &only_men("synthetic-unknown-sex"), None).await?;
    assert_eq!(
        judged_as(&mut tx, alex, row, None).await?,
        (flag("H"), None, Some(80.0), false)
    );

    let both = json!([sex_range(FOR_MEN, 80.0), sex_range(FOR_WOMEN, 50.0)]);
    let row = stored_by_1_0_6(
        &mut tx,
        &env,
        &fam,
        &glucose("synthetic-first-of-two", 60.0, both.clone()),
        None,
    )
    .await?;
    assert_eq!(
        judged_as(&mut tx, alex, row, Some("female")).await?,
        (flag("H"), None, Some(50.0), false)
    );

    // typed by a reviewer over the queued 80: the women's own number, on a man
    let typed = stored_by_1_0_6(
        &mut tx,
        &env,
        &fam,
        &glucose("synthetic-typed-over", 60.0, both),
        Some((None, Some(50.0))),
    )
    .await?;
    assert_eq!(
        judged_as(&mut tx, alex, typed, Some("male")).await?,
        (flag("H"), None, Some(50.0), false)
    );
    Ok(())
}

/// Issue 532: a result whose limits stop judging keeps the flag its lab sent, and its stored resource
/// offers no limits another reader could judge it by.
#[tokio::test]
async fn an_unfit_range_leaves_the_flag_the_lab_sent_and_exports_no_limits() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    // with 95 the old judgement was the lab's own flag: only what the row says of its range changes
    for (id, value, was) in [("synthetic-lab-flag", 60.0, "N"), ("synthetic-same-flag", 95.0, "H")] {
        let mut sent = glucose(id, value, json!([sex_range(FOR_MEN, 80.0)]));
        sent["interpretation"] = json!([{"coding": [{"system":
            "http://terminology.hl7.org/CodeSystem/v3-ObservationInterpretation", "code": "H"}]}]);
        let row = stored_by_1_0_6(&mut tx, &env, &fam, &sent, None).await?;
        assert_eq!(bounds(&mut tx, row).await?.0.as_deref(), Some(was));
        assert_eq!(
            judged_as(&mut tx, alex, row, Some("female")).await?,
            (Some("H".to_string()), None, Some(80.0), true),
            "{id}"
        );
        let now = current_of(&mut tx, row).await?.0;
        let fhir: Value = sqlx::query_scalar("select fhir from observation where id = $1")
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
        let range = &fhir["referenceRange"][0];
        assert!(range.get("low").is_none() && range.get("high").is_none(), "{fhir}");
        assert!(
            range.to_string().contains("< 80"),
            "the text the lab sent stays as evidence: {fhir}"
        );
        sqlx::query("update profile set sex_at_birth = 'male' where id = $1")
            .bind(alex)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

/// A glucose of 60 mg/dL sent with a range for each sex: normal for a man (up to 80), high for a woman
/// (up to 40).
fn glucose_by_sex(id: &str) -> Value {
    let range = |code: &str, high: f64| {
        json!({"high": ucum(high, "mg/dL", "mg/dL"),
            "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": code}]}]})
    };
    let mut sent = glucose(id, 60.0, json!([range("248153007", 80.0), range("248152002", 40.0)]));
    sent["code"]["text"] = json!("Glucose");
    sent
}

/// Correct the sex at birth of `profile` to female, and queue the re-derivation, as the identity route
/// does.
async fn correct_sex(conn: &mut PgConnection, profile: Uuid) -> R {
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(profile)
        .execute(&mut *conn)
        .await?;
    ownhealth_core::jobs::enqueue_after_commit(
        conn,
        "normalize.rederive",
        &json!({"profile_id": profile.to_string()}),
        &format!("normalize.rederive:identity:{profile}"),
    )
    .await?;
    Ok(())
}

/// Run the next queued re-derivation as a worker does: claimed, run, completed. False when none waits.
async fn rederive_next(pool: &sqlx::PgPool) -> anyhow::Result<bool> {
    let kinds = ["normalize.rederive".to_string()];
    let Some(job) = ownhealth_core::jobs::claim(pool, "core", "synthetic-worker", Some(&kinds)).await? else {
        return Ok(false);
    };
    let profile = job.payload["profile_id"].as_str().map(Uuid::parse_str).transpose()?;
    let mut tx = pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, profile, None).await?;
    tx.commit().await?;
    anyhow::ensure!(
        ownhealth_core::jobs::complete(pool, &job, "synthetic-worker", None).await?,
        "the job lost its lease"
    );
    Ok(true)
}

/// Whether a backend waits for a lock that backend `holder` holds, asked until one does or `task` ends.
async fn waits_for<T>(pool: &sqlx::PgPool, holder: i32, task: &tokio::task::JoinHandle<T>) -> anyhow::Result<bool> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let waits: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waits || task.is_finished() {
                return anyhow::Ok(waits);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?
}

/// Issue 572: a correction by hand keeps the range the source sent, and only a re-derivation picks the
/// one for a corrected sex. One that lists the row this correction replaces waits for it, skips it and
/// does not see the new one. `running`: the worker took the job and waits on the row before the
/// correction is stored; otherwise the job is still queued then.
async fn corrected_during_a_rederivation(running: bool) -> R {
    use ownhealth_core::observations::get_observation_for_profile;
    use ownhealth_ingest_structured::manual::{ManualBuildIn, prepare_manual_observation};
    let env = Env::new().await?;
    let pool = env.db.pool.clone();
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (reviewer, alex) = (fam.user("alex"), fam.profile("alex"));
    let sent = glucose_by_sex("synthetic-corrected-meanwhile");
    let held = hold_reviewed_rows(&mut tx, &env, &fam, "corrected-meanwhile", "urn:labnorte", &sent).await?;
    let row = review::accept(&mut tx, held[0].id, reviewer, None).await?[0];
    tx.commit().await?;
    while rederive_next(&pool).await? {}
    let mut tx = env.tx().await?;
    correct_sex(&mut tx, alex).await?;
    tx.commit().await?;

    let mut entry = env.tx().await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *entry)
        .await?;
    let previous = get_observation_for_profile(&mut entry, alex, row)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the accepted row"))?;
    let timing = previous.timing();
    let prepared = prepare_manual_observation(
        &mut entry,
        &ManualBuildIn {
            profile_id: alex,
            user_id: reviewer,
            name: &previous.printed_name,
            value: "65",
            value_cmp: None,
            unit: Some("mg/dL"),
            ref_low: None,
            ref_high: None,
            ref_text: None,
            timing,
            category: None,
            loinc: None,
            value_code: None,
            previous: Some(&previous),
            reproductive_facts: true,
            clear_range: false,
        },
    )
    .await?;
    let worker = pool.clone();
    let judge = async move { rederive_next(&worker).await };
    let judging = if running {
        // the lock the correction takes first on the row it replaces
        sqlx::query("select 1 from observation where id = $1 for update")
            .bind(row)
            .execute(&mut *entry)
            .await?;
        let task = tokio::spawn(judge);
        assert!(
            waits_for(&pool, holder, &task).await?,
            "the re-derivation did not wait for the correction"
        );
        correct_by_hand(&mut entry, &previous, prepared.observation, reviewer).await?;
        task
    } else {
        correct_by_hand(&mut entry, &previous, prepared.observation, reviewer).await?;
        // a worker asks for the job now: it may wait on the row, or find that the job must wait
        let task = tokio::spawn(judge);
        waits_for(&pool, holder, &task).await?;
        task
    };
    entry.commit().await?;
    judging.await??;
    while rederive_next(&pool).await? {}

    let mut conn = pool.acquire().await?;
    let current = current_of(&mut conn, row).await?.0;
    let (flag, _, high, basis) = bounds(&mut conn, current).await?;
    assert_eq!((flag.as_deref(), high), (Some("H"), Some(40.0)), "{basis}");
    Ok(())
}

/// Store `replacement` as a person's correction of `previous`: it still has the range `previous` had.
async fn correct_by_hand(
    conn: &mut PgConnection,
    previous: &ownhealth_core::observations::Observation,
    replacement: ownhealth_core::observations::ObservationIn,
    reviewer: Uuid,
) -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let saved = ownhealth_core::observations::correct_observation(
        &mut *conn,
        previous,
        replacement,
        &SrcRef::New(SrcIn::manual(Some(reviewer))),
        "corrected",
        reviewer,
        &previous.timing(),
    )
    .await?;
    assert_eq!(bounds(conn, saved.id).await?.2, Some(80.0), "the range it had");
    Ok(())
}

#[tokio::test]
async fn a_value_corrected_while_results_are_judged_again_gets_the_range_for_the_corrected_sex() -> R {
    corrected_during_a_rederivation(true).await
}

#[tokio::test]
async fn a_value_corrected_before_results_are_judged_again_gets_the_range_for_the_corrected_sex() -> R {
    corrected_during_a_rederivation(false).await
}

/// The flag, the limits and whether they are unfit, of a waiting item as its review card shows them.
type Shown = (Option<String>, Option<f64>, Option<f64>, bool);

/// `item` as its review card shows it now: its result, and its checks that tell of the range.
async fn card(conn: &mut PgConnection, item: Uuid) -> anyhow::Result<(Shown, Vec<Value>)> {
    let item = review::get_item(&mut *conn, item).await?.expect("the item");
    let mut shown = Map::new();
    shown.insert("status".into(), json!(item.status));
    shown.insert("payload".into(), item.payload.clone());
    shown.insert("reasons".into(), json!(item.reasons));
    let reader: Option<&ownhealth_core::access::Permission> = None;
    ownhealth_normalize::show_held_judgement(conn, reader, &mut shown).await?;
    let observation = &shown["payload"]["observation"];
    let limit = |key: &str| match &observation[key] {
        Value::String(text) => text.parse().ok(),
        number => number.as_f64(),
    };
    let checks = shown["payload"]["checks"].as_array().cloned().unwrap_or_default();
    let result = (
        observation["interpretation"].as_str().map(String::from),
        limit("ref_low"),
        limit("ref_high"),
        observation["ref_basis"]["unfit"] == true,
    );
    let told = checks.into_iter().filter(ownhealth_normalize::check_tells_judgement);
    Ok((result, told.collect()))
}

async fn set_sex(conn: &mut PgConnection, profile: Uuid, sex: &str) -> R {
    sqlx::query("update profile set sex_at_birth = $2 where id = $1")
        .bind(profile)
        .bind(sex)
        .execute(conn)
        .await?;
    Ok(())
}

/// The payload of `item` as release 1.0.6 queued it: the first range sent, whoever it is for, and nothing
/// that says where it came from.
async fn queued_by_1_0_6(conn: &mut PgConnection, item: Uuid, first: f64, flag: &str) -> R {
    sqlx::query(
        "update review_item set payload = jsonb_set(payload, '{observation}', (payload->'observation') || $2) \
         where id = $1",
    )
    .bind(item)
    .bind(
        json!({"ref_low": null, "ref_high": first.to_string(), "printed_ref_range": format!("< {first}"),
        "ref_applies": null, "ref_basis": null, "interpretation": flag}),
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Issue 573: a result that waits for review is accepted with the range for the profile as it is then, and
/// its card shows that range before the accept.
#[tokio::test]
async fn a_waiting_result_is_shown_and_accepted_with_the_range_for_the_corrected_sex() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, reviewer) = (fam.profile("alex"), fam.user("alex"));
    let man = (Some("N".to_string()), None, Some(80.0), false);
    let woman = (Some("H".to_string()), None, Some(40.0), false);
    for old in [false, true] {
        set_sex(&mut tx, alex, "male").await?;
        let id = format!("synthetic-waiting-{old}");
        // the women's range first, as the one 1.0.6 took
        let sent = glucose(&id, 60.0, json!([sex_range(FOR_WOMEN, 40.0), sex_range(FOR_MEN, 80.0)]));
        let item = hold_reviewed_rows(&mut tx, &env, &fam, &id, "urn:labnorte", &sent).await?[0].id;
        if old {
            queued_by_1_0_6(&mut tx, item, 40.0, "H").await?;
        }
        for (sex, expected) in [("male", &man), ("female", &woman), ("male", &man), ("female", &woman)] {
            set_sex(&mut tx, alex, sex).await?;
            assert_eq!(
                &card(&mut tx, item).await?.0,
                expected,
                "the card for {sex}, old: {old}"
            );
        }
        let row = review::accept(&mut tx, item, reviewer, None).await?[0];
        let (flag, low, high, basis) = bounds(&mut tx, row).await?;
        assert_eq!((flag, low, high, basis["unfit"] == true), woman, "accepted, old: {old}");
        // the next passes leave it, and a profile corrected back judges it again
        assert_eq!(judged_as(&mut tx, alex, row, Some("female")).await?, woman);
        assert_eq!(judged_as(&mut tx, alex, row, Some("male")).await?, man);
        // decided: the item reads as it was queued
        let first = if old { &woman } else { &man };
        assert_eq!(&card(&mut tx, item).await?.0, first, "the decided card, old: {old}");
    }
    Ok(())
}

/// Issue 573, for a printed range: the card of a waiting result shows what accepting it now stores, for the
/// sex the profile has now.
#[tokio::test]
async fn a_waiting_printed_result_is_shown_as_it_would_be_accepted() -> R {
    ownhealth_ingest_structured::register_judge();
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (pid, reviewer) = (fam.profile("alex"), fam.user("alex"));
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(pid)
        .fetch_one(&mut *tx)
        .await?;
    let payload = json!({
        "observation": {
            "profile_id": pid, "printed_name": "syntheticmenonly", "printed_value": "185", "printed_unit": "mg/dL",
            "printed_ref_range": "Men: <170", "value_num": "185", "ref_high": "170", "ref_applies": {"sex": "male"},
            "alias_group": "syntheticmenonly", "unit_ucum": "mg/dL", "interpretation": "H",
            "derivation_version": "v", "effective_at": "2025-05-10T12:00:00Z",
        },
        "src": {"kind": "manual", "profile_id": pid},
        "checks": [{"name": "value", "ok": true}, {"name": "range", "ok": true}],
    });
    let item = review::create_item(
        &mut tx,
        &review::ReviewItemIn {
            kind: "candidate_row".into(),
            household_id: Some(household),
            profile_id: Some(pid),
            payload: payload.clone(),
            ..Default::default()
        },
    )
    .await?;
    for (sex, expected) in [("male", (Some("H"), false)), ("female", (None, true))] {
        sqlx::query("update profile set sex_at_birth = $2 where id = $1")
            .bind(pid)
            .bind(sex)
            .execute(&mut *tx)
            .await?;
        let mut card = serde_json::Map::new();
        card.insert("payload".into(), payload.clone());
        let reader: Option<&ownhealth_core::access::Permission> = None;
        ownhealth_normalize::show_held_judgement(&mut tx, reader, &mut card).await?;
        let shown = &card["payload"]["observation"];
        let unfit = shown["ref_basis"]["unfit"] == true;
        assert_eq!(
            (shown["interpretation"].as_str(), unfit),
            expected,
            "the card for {sex}"
        );
        assert_eq!(shown["printed_ref_range"], "Men: <170");
    }
    let row = review::accept(&mut tx, item, reviewer, None).await?[0];
    let stored: (Option<String>, bool) = sqlx::query_as(
        "select interpretation, coalesce(ref_basis->'unfit' = 'true', false) from observation where id = $1",
    )
    .bind(row)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(stored, (None, true), "as the card showed it");
    Ok(())
}

/// A waiting result queued with no basis whose range still stands takes only the flag it is accepted with: the
/// range check that failed when it was queued is why it waits, so the card keeps it and its reason. One queued
/// with its basis was judged then, so a check that no longer holds goes with the flag it told of.
#[tokio::test]
async fn a_waiting_result_with_the_same_range_keeps_the_check_it_waits_for() -> R {
    ownhealth_ingest_structured::register_judge();
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let failed =
        json!([{"name": "range", "ok": false, "reason": "range_parse", "detail": "unit inside the range cell"}]);
    for (basis, keeps) in [
        (Value::Null, true),
        (json!({"source": "printed", "unit": "mg/dL", "lang": "es"}), false),
    ] {
        let mut card = Map::new();
        card.insert("reasons".into(), json!(["range_parse"]));
        card.insert(
            "payload".into(),
            json!({
                "observation": {
                    "profile_id": fam.profile("alex"), "printed_name": "syntheticwaiting", "printed_value": "185",
                    "printed_unit": "mg/dL", "printed_ref_range": "< 170 mg/dl", "value_num": "185",
                    "alias_group": "syntheticwaiting", "unit_ucum": "mg/dL", "ref_basis": basis,
                    "derivation_version": "v", "effective_at": "2025-05-10T12:00:00Z",
                },
                "src": {"kind": "manual", "profile_id": fam.profile("alex")},
                "checks": failed.clone(),
            }),
        );
        let reader: Option<&ownhealth_core::access::Permission> = None;
        ownhealth_normalize::show_held_judgement(&mut tx, reader, &mut card).await?;
        let payload = &card["payload"];
        assert_eq!(payload["observation"]["interpretation"], "H");
        let waits_for = if keeps { json!(["range_parse"]) } else { json!([]) };
        assert_eq!(card["reasons"], waits_for, "{payload}");
        assert_eq!(payload["checks"] == failed, keeps, "{payload}");
    }
    Ok(())
}

/// Issue 573: a limit of the range picked now for an item an older release queued is kept beside a typed one
/// in the unit that range was sent in, also when a range for someone else has the same number in another unit.
#[tokio::test]
async fn a_limit_picked_now_for_an_older_waiting_result_is_kept_in_its_own_unit() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, reviewer) = (fam.profile("alex"), fam.user("alex"));
    let mut other_unit = sex_range(FOR_MEN, 40.0);
    other_unit["high"] = ucum(40.0, "mmol/L", "mmol/L");
    let ranges = json!([sex_range(FOR_MEN, 80.0), other_unit, sex_range(FOR_WOMEN, 40.0)]);
    set_sex(&mut tx, alex, "female").await?;
    let id = "synthetic-waiting-two-units";
    let item = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &glucose(id, 60.0, ranges)).await?[0].id;
    queued_by_1_0_6(&mut tx, item, 80.0, "N").await?;
    assert_eq!(
        card(&mut tx, item).await?.0,
        (Some("H".to_string()), None, Some(40.0), false)
    );
    let edit = json!({"ref_low": "5", "shown_range": shown_range(&mut tx, item).await?});
    let row = review::accept(&mut tx, item, reviewer, Some(&edit)).await?[0];
    let (flag, low, high, basis) = bounds(&mut tx, row).await?;
    assert_eq!((flag.as_deref(), low, high), (Some("H"), Some(5.0), Some(40.0)));
    assert_eq!(
        (&basis["source"], &basis["unit"]),
        (&json!("typed"), &json!("mg/dL")),
        "{basis}"
    );
    Ok(())
}

/// Issue 573: a result accepted with the range of the sex the profile had when it was queued is put right by
/// the pass of issue 532, whichever release accepted it.
#[tokio::test]
async fn a_result_accepted_with_the_range_of_the_former_sex_is_repaired_by_the_next_pass() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, reviewer) = (fam.profile("alex"), fam.user("alex"));
    let ranges = json!([sex_range(FOR_MEN, 80.0), sex_range(FOR_WOMEN, 40.0)]);
    let older = stored_by_1_0_6(
        &mut tx,
        &env,
        &fam,
        &glucose("synthetic-kept-old", 60.0, ranges.clone()),
        None,
    )
    .await?;
    let sent = glucose("synthetic-kept-new", 60.0, ranges);
    let item = hold_reviewed_rows(&mut tx, &env, &fam, "synthetic-kept-new", "urn:labnorte", &sent).await?[0].id;
    let newer = review::accept(&mut tx, item, reviewer, None).await?[0];
    for row in [older, newer] {
        let (flag, _, high, _) = bounds(&mut tx, row).await?;
        assert_eq!((flag.as_deref(), high), (Some("N"), Some(80.0)), "the range for a man");
        assert_eq!(
            judged_as(&mut tx, alex, row, Some("female")).await?,
            (Some("H".to_string()), None, Some(40.0), false)
        );
        set_sex(&mut tx, alex, "male").await?;
        ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
    }
    Ok(())
}

/// Issue 573: limits a reviewer typed or removed on the item are stored as they left them, for a corrected
/// profile too, and limits of an older item that fit nobody else judge nothing on the card or once stored.
#[tokio::test]
async fn a_reviewers_limits_stand_and_unfit_ones_judge_nothing_when_a_waiting_result_is_accepted() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, reviewer) = (fam.profile("alex"), fam.user("alex"));
    let both = json!([sex_range(FOR_MEN, 80.0), sex_range(FOR_WOMEN, 40.0)]);
    let men = json!([sex_range(FOR_MEN, 80.0)]);
    let typed = |flag: &str, high: f64| (Some(flag.to_string()), None, Some(high), false);
    let none = (None, None, None, false);
    // queued for a man, shown and accepted for a woman, then the profile is corrected back
    for (id, ranges, edit, expected, later) in [
        (
            "synthetic-typed",
            &both,
            json!({"ref_low": null, "ref_high": "50"}),
            typed("H", 50.0),
            typed("H", 50.0),
        ),
        // the limit first queued, typed over the one the card shows
        (
            "synthetic-typed-queued",
            &both,
            json!({"ref_high": "80"}),
            typed("N", 80.0),
            typed("N", 80.0),
        ),
        // the limit the card shows, sent back as it is: no edit, so a corrected profile picks again
        (
            "synthetic-sent-back",
            &both,
            json!({"ref_low": null, "ref_high": "40"}),
            typed("H", 40.0),
            typed("N", 80.0),
        ),
        (
            "synthetic-removed",
            &both,
            json!({"printed_ref_range": null}),
            none.clone(),
            none.clone(),
        ),
        // removed on a card that shows no range, since none fits a woman
        (
            "synthetic-removed-none",
            &men,
            json!({"printed_ref_range": null}),
            none.clone(),
            none.clone(),
        ),
    ] {
        set_sex(&mut tx, alex, "male").await?;
        let sent = glucose(id, 60.0, ranges.clone());
        let item = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?[0].id;
        set_sex(&mut tx, alex, "female").await?;
        let mut edit = edit;
        edit["shown_range"] = shown_range(&mut tx, item).await?;
        let row = review::accept(&mut tx, item, reviewer, Some(&edit)).await?[0];
        let (flag, low, high, basis) = bounds(&mut tx, row).await?;
        assert_eq!((flag, low, high, basis["unfit"] == true), expected, "{id}: {basis}");
        assert_eq!(judged_as(&mut tx, alex, row, Some("male")).await?, later, "{id}, later");
    }

    set_sex(&mut tx, alex, "male").await?;
    let only = glucose("synthetic-only-women", 60.0, json!([sex_range(FOR_WOMEN, 40.0)]));
    let item = hold_reviewed_rows(&mut tx, &env, &fam, "synthetic-only-women", "urn:labnorte", &only).await?[0].id;
    queued_by_1_0_6(&mut tx, item, 40.0, "H").await?;
    let unfit = (None, None, Some(40.0), true);
    let (shown, checks) = card(&mut tx, item).await?;
    assert_eq!(shown, unfit, "the card");
    assert!(
        checks.is_empty(),
        "no check tells of a range that judges nothing: {checks:?}"
    );
    let row = review::accept(&mut tx, item, reviewer, None).await?[0];
    let (flag, low, high, basis) = bounds(&mut tx, row).await?;
    assert_eq!((flag, low, high, basis["unfit"] == true), unfit, "accepted");
    assert_eq!(judged_as(&mut tx, alex, row, Some("male")).await?, unfit, "later");
    Ok(())
}

/// Issue 573: an edit of the range made on a card whose range moved before the accept is refused, whatever it
/// types, leaves out or sends back, and the item stays open. With word of the range now shown, an unchanged
/// echo is no edit and a limit typed stands; so does one typed on a card that still stands.
#[tokio::test]
async fn a_limit_typed_on_a_card_that_went_stale_is_never_dropped() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, reviewer) = (fam.profile("alex"), fam.user("alex"));
    let limits = |flag: &str, high: f64| (Some(flag.to_string()), None, Some(high), false);
    let plain = json!([sex_range(FOR_MEN, 80.0), sex_range(FOR_WOMEN, 40.0)]);
    let mut texted = plain.clone();
    texted[0]["text"] = json!("<= 80");
    texted[1]["text"] = json!("<= 40");
    // the range for a woman has a low limit too, which the card for a man does not show
    let mut two_ended = plain.clone();
    two_ended[1]["low"] = ucum(10.0, "mg/dL", "mg/dL");
    let shown_to_a_man = json!({"ref_low": null, "ref_high": "80", "printed_ref_range": null});
    let cleared = json!({"ref_low": null, "ref_high": null, "printed_ref_range": null});

    // queued and shown for a man, then the profile is corrected
    let mut taken = Vec::new();
    for (id, ranges, edit) in [
        ("synthetic-stale-typed", &plain, json!({"ref_high": "40"})),
        (
            "synthetic-stale-both",
            &plain,
            json!({"ref_low": null, "ref_high": "40"}),
        ),
        ("synthetic-stale-echo", &plain, json!({"ref_high": "80"})),
        (
            "synthetic-stale-told",
            &plain,
            json!({"ref_high": "40", "shown_range": shown_to_a_man}),
        ),
        (
            "synthetic-stale-told-echo",
            &plain,
            json!({"ref_high": "80", "shown_range": shown_to_a_man}),
        ),
        (
            "synthetic-stale-old-text",
            &texted,
            json!({"ref_high": "40", "printed_ref_range": "<= 80"}),
        ),
        (
            "synthetic-stale-old-limit",
            &texted,
            json!({"ref_high": "80", "printed_ref_range": "<= 40"}),
        ),
        ("synthetic-stale-unseen-low", &two_ended, json!({"ref_high": "50"})),
        (
            "synthetic-stale-cleared-high",
            &two_ended,
            json!({"ref_high": null, "printed_ref_range": null}),
        ),
        ("synthetic-stale-cleared", &two_ended, cleared.clone()),
    ] {
        set_sex(&mut tx, alex, "male").await?;
        let sent = glucose(id, 60.0, ranges.clone());
        let item = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?[0].id;
        assert_eq!(card(&mut tx, item).await?.0, limits("N", 80.0), "{id}: for a man");
        set_sex(&mut tx, alex, "female").await?;
        let answer = review::accept(&mut tx, item, reviewer, Some(&edit)).await;
        let refused = matches!(&answer, Err(Error::Review(why)) if why.contains("shown_range"));
        let status = review::get_item(&mut tx, item).await?.expect("the item").status;
        if !refused || status != "open" {
            taken.push(id);
        }
    }
    assert!(taken.is_empty(), "not refused as stale: {taken:?}");

    // the card as it is now, for a woman: a limit typed stands, a range cleared is gone, an echo is no edit
    let gone = (None, None, None, false);
    for (id, ranges, edit, as_man) in [
        (
            "synthetic-fresh-typed",
            &plain,
            json!({"ref_high": "50"}),
            limits("H", 50.0),
        ),
        ("synthetic-fresh-cleared", &two_ended, cleared, gone),
        (
            "synthetic-fresh-echo",
            &plain,
            json!({"ref_high": "40"}),
            limits("N", 80.0),
        ),
    ] {
        set_sex(&mut tx, alex, "male").await?;
        let sent = glucose(id, 60.0, ranges.clone());
        let item = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?[0].id;
        set_sex(&mut tx, alex, "female").await?;
        let mut edit = edit;
        edit["shown_range"] = shown_range(&mut tx, item).await?;
        let row = review::accept(&mut tx, item, reviewer, Some(&edit)).await?[0];
        assert_eq!(judged_as(&mut tx, alex, row, Some("male")).await?, as_man, "{id}");
    }

    // a card that still stands needs no word of it: the limit typed survives a later change
    set_sex(&mut tx, alex, "male").await?;
    let sent = glucose("synthetic-standing", 60.0, plain);
    let item = hold_reviewed_rows(&mut tx, &env, &fam, "synthetic-standing", "urn:labnorte", &sent).await?[0].id;
    let row = review::accept(&mut tx, item, reviewer, Some(&json!({"ref_high": "40"}))).await?[0];
    for sex in ["female", "male"] {
        assert_eq!(
            judged_as(&mut tx, alex, row, Some(sex)).await?,
            limits("H", 40.0),
            "standing, as {sex}"
        );
    }
    Ok(())
}

/// The range the review card of `item` shows now, as an edit made on it says it (`shown_range`).
async fn shown_range(conn: &mut PgConnection, item: Uuid) -> anyhow::Result<Value> {
    let item = review::get_item(&mut *conn, item).await?.expect("the item");
    let mut shown = Map::new();
    shown.insert("status".into(), json!(item.status));
    shown.insert("payload".into(), item.payload.clone());
    let reader: Option<&ownhealth_core::access::Permission> = None;
    ownhealth_normalize::show_held_judgement(conn, reader, &mut shown).await?;
    let observation = &shown["payload"]["observation"];
    Ok(
        json!({"ref_low": observation["ref_low"], "ref_high": observation["ref_high"],
        "printed_ref_range": observation["printed_ref_range"]}),
    )
}

/// A reviewer of one profile who may not read its sensitive results.
struct NoSensitive(Uuid);

impl ownhealth_normalize::ResultReader for NoSensitive {
    fn profile_id(&self) -> Uuid {
        self.0
    }

    fn sex_at_birth(&self) -> Option<&str> {
        Some("female")
    }

    fn reads(&self, _scope: &str) -> bool {
        true
    }

    fn reads_sensitive(&self, _scope: &str) -> bool {
        false
    }
}

/// Issue 573: an item 1.0.6 queued does not say that its source also sent a range for pregnancy. Its card
/// reads it from the resource, so a reviewer without `read:sensitive` is shown it unassessed, as the
/// accepted result is. A result that cannot be judged is shown as it was queued.
#[tokio::test]
async fn an_older_waiting_result_with_a_pregnancy_range_is_shown_unassessed_without_the_scope() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    set_sex(&mut tx, alex, "female").await?;
    let id = "synthetic-waiting-pregnancy";
    let sent = glucose_with_pregnancy_range(id, 95.0);
    let item = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?[0].clone();
    let mut payload = item.payload.clone();
    assert_eq!(payload["observation"]["interpretation"], "N");
    payload["observation"]["ref_basis"] = Value::Null;
    let mut shown = Map::new();
    shown.insert("status".into(), json!("open"));
    shown.insert("payload".into(), payload.clone());
    ownhealth_normalize::show_held_judgement(&mut tx, Some(&NoSensitive(alex)), &mut shown).await?;
    let observation = &shown["payload"]["observation"];
    for key in [
        "interpretation",
        "ref_low",
        "ref_high",
        "ref_basis",
        "printed_ref_range",
    ] {
        assert_eq!(observation[key], Value::Null, "{key}: {observation}");
    }
    let checks = shown["payload"]["checks"].as_array().expect("checks");
    assert!(
        !checks.iter().any(ownhealth_normalize::check_tells_judgement),
        "{checks:?}"
    );

    payload["observation"]["profile_id"] = json!(Uuid::new_v4());
    let mut broken = Map::new();
    broken.insert("status".into(), json!("open"));
    broken.insert("payload".into(), payload.clone());
    let reader: Option<&NoSensitive> = None;
    ownhealth_normalize::show_held_judgement(&mut tx, reader, &mut broken).await?;
    assert_eq!(broken["payload"]["observation"], payload["observation"]);
    Ok(())
}

/// Issue 573: on a card that shows no range, since the only one sent is for men, clearing the text removes the
/// range for good, whoever the item was queued for; clearing one limit is no edit, and never brings back the
/// other limit of the range that was queued.
#[tokio::test]
async fn clearing_a_card_that_shows_no_range_never_brings_the_queued_one_back() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, reviewer) = (fam.profile("alex"), fam.user("alex"));
    let mut men = sex_range(FOR_MEN, 80.0);
    men["low"] = ucum(10.0, "mg/dL", "mg/dL");
    let none = (None, None, None, false);
    let picked = (Some("N".to_string()), Some(10.0), Some(80.0), false);
    for (id, queued_for, edit, later) in [
        (
            "synthetic-clear-text-man",
            "male",
            json!({"printed_ref_range": null}),
            &none,
        ),
        (
            "synthetic-clear-text-woman",
            "female",
            json!({"printed_ref_range": null}),
            &none,
        ),
        ("synthetic-clear-high", "male", json!({"ref_high": null}), &picked),
        ("synthetic-clear-low", "male", json!({"ref_low": null}), &picked),
    ] {
        set_sex(&mut tx, alex, queued_for).await?;
        let sent = glucose(id, 60.0, json!([men]));
        let item = hold_reviewed_rows(&mut tx, &env, &fam, id, "urn:labnorte", &sent).await?[0].id;
        set_sex(&mut tx, alex, "female").await?;
        assert_eq!(card(&mut tx, item).await?.0, none, "{id}, the card");
        let mut edit = edit;
        edit["shown_range"] = shown_range(&mut tx, item).await?;
        let row = review::accept(&mut tx, item, reviewer, Some(&edit)).await?[0];
        let (flag, low, high, basis) = bounds(&mut tx, row).await?;
        assert_eq!((flag, low, high, basis["unfit"] == true), none, "{id}: {basis}");
        assert_eq!(
            &judged_as(&mut tx, alex, row, Some("male")).await?,
            later,
            "{id}, later"
        );
    }
    Ok(())
}

/// Alex's file with one Observation: `panel` as its lab sent it, in the export `id`.
async fn import_panel(
    conn: &mut PgConnection,
    env: &Env,
    fam: &ownhealth_core::demo::Family,
    id: &str,
    panel: &Value,
) -> anyhow::Result<(Uuid, ownhealth_core::ingest::ImportSummary)> {
    let ips: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let patient = ips["entry"]
        .as_array()
        .and_then(|e| e.iter().find(|x| x["resource"]["resourceType"] == "Patient"))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("patient"))?;
    let mut panel = panel.clone();
    panel["subject"] = json!({"reference": "Patient/alex-rivera"});
    let bundle = json!({
        "resourceType": "Bundle", "id": id, "type": "collection",
        "entry": [patient, {"fullUrl": "urn:uuid:synthetic-panel", "resource": panel}],
    });
    let doc = store_doc(
        conn,
        &env.blobs,
        fam,
        "alex",
        &serde_json::to_vec(&bundle)?,
        "panel.json",
        JSON,
    )
    .await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

/// A titre sent as a ratio, a range, a number and a result the lab could not measure.
fn mixed_panel() -> Value {
    lab_panel(
        "synthetic-mixed",
        vec![
            json!({"code": lab_coded("5048-4"),
                   "valueRatio": {"numerator": {"value": 1}, "denominator": {"value": 160}}}),
            json!({"code": lab_coded("1988-5"),
                   "valueRange": {"low": ucum_int(5, "mg/L"), "high": ucum_int(10, "mg/L")}}),
            json!({"code": lab_coded("2345-7"), "valueQuantity": ucum_int(94, "mg/dL")}),
            json!({"code": lab_coded("2160-0"), "dataAbsentReason": {"text": "Muestra hemolizada"}}),
        ],
    )
}

fn ucum_int(value: i64, unit: &str) -> Value {
    json!({"value": value, "unit": unit, "system": "http://unitsofmeasure.org", "code": unit})
}

/// The value columns of the rows stored from a panel, by the part they came from.
type StoredValue = (String, Option<Decimal>, Option<Decimal>, Option<String>);
/// The same with the import reference first.
type StoredRow = (String, String, Option<Decimal>, Option<Decimal>, Option<String>);

async fn stored_values(conn: &mut PgConnection, profile: Uuid) -> anyhow::Result<BTreeMap<String, StoredValue>> {
    let rows: Vec<StoredRow> = sqlx::query_as(
        "select s.import_ref, o.printed_value, o.value_num, o.value_canonical, o.value_text \
         from observation o join src s on s.id = o.src_id where o.profile_id = $1 and o.status = 'current'",
    )
    .bind(profile)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(reference, printed, num, canonical, text)| {
            let part = reference.rsplit_once('#').map_or("", |(_, part)| part).to_string();
            (part, (printed, num, canonical, text))
        })
        .collect())
}

/// Each component of a panel has one outcome in the import's counts: a result, a review item or a
/// named skip. A ratio and a range keep their text and give no number, before and after a person
/// accepts them.
#[tokio::test]
async fn every_component_of_a_mixed_panel_has_one_outcome() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let sent = mixed_panel();
    let (doc, s) = import_panel(&mut tx, &env, &fam, "mixed-a", &sent).await?;
    assert_eq!((s.accepted, s.queued, s.skipped), (2, 1, 1), "{s:?}");
    assert_eq!(s.reasons.get("skip:component_absent"), Some(&1), "{s:?}");

    let rows = stored_values(&mut tx, p).await?;
    assert_eq!(
        rows.keys().map(String::as_str).collect::<Vec<_>>(),
        ["component0", "component2"]
    );
    assert_eq!(
        rows["component0"],
        ("1:160".to_string(), None, None, Some("1:160".to_string()))
    );
    assert_eq!(rows["component2"].1, Some(Decimal::from(94)));

    let held = items(&mut tx, doc, None).await?;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].kind, "candidate_row");
    assert_eq!(held[0].reasons, ["value_is_range"]);
    let waiting = &held[0].payload["observation"];
    assert_eq!(waiting["printed_value"], "5 - 10 mg/L");
    assert_eq!(waiting["value_num"], Value::Null);
    assert_eq!(waiting["value_canonical"], Value::Null);

    let accepted = review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;
    assert_eq!(accepted.len(), 1);
    let rows = stored_values(&mut tx, p).await?;
    assert_eq!(
        rows["component1"],
        ("5 - 10 mg/L".to_string(), None, None, Some("5 - 10 mg/L".to_string()))
    );
    let (_, _, fhir, _, _) = stored_row(&mut tx, accepted[0]).await?;
    assert_eq!(fhir["component"][1]["valueRange"], sent["component"][1]["valueRange"]);
    Ok(())
}

/// The same panel in a second export adds nothing, and its counts still name every component.
#[tokio::test]
async fn a_mixed_panel_sent_again_accounts_for_every_component() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let (first, _) = import_panel(&mut tx, &env, &fam, "mixed-a", &mixed_panel()).await?;
    let (second, s) = import_panel(&mut tx, &env, &fam, "mixed-b", &mixed_panel()).await?;
    assert_eq!((s.accepted, s.queued, s.skipped), (0, 0, 4), "{s:?}");
    assert_eq!(s.reasons, reasons(&[("duplicate", 3), ("skip:component_absent", 1)]));
    assert_eq!(stored_values(&mut tx, p).await?.len(), 2);
    assert_eq!(items(&mut tx, first, None).await?.len(), 1);
    assert!(items(&mut tx, second, None).await?.is_empty());
    Ok(())
}

/// A panel with a value of its own counts it beside its components. A component that sent nothing,
/// or a type with no text or number to show, is a skip that names which.
#[tokio::test]
async fn a_panel_with_its_own_value_names_the_components_it_cannot_read() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let mut panel = lab_panel(
        "synthetic-own-value",
        vec![
            json!({"code": lab_coded("2345-7"), "valueQuantity": ucum_int(94, "mg/dL")}),
            json!({"code": lab_coded("2160-0")}),
            json!({"code": lab_coded("2160-0"), "valueQuantity": {"unit": "mg/dL"}}),
            json!({"code": {"text": "Synthetic trace"}, "valueSampledData": {
                "origin": {"value": 0}, "period": 10, "dimensions": 1, "data": "1 2 3"}}),
            json!({"code": {"text": "Synthetic collection"}, "valuePeriod": {"start": "2026-05-11", "end": "2026-05-12"}}),
        ],
    );
    panel["code"] = lab_coded("4548-4");
    panel["valueQuantity"] = json!({"value": 5.9, "unit": "%", "system": "http://unitsofmeasure.org", "code": "%"});
    let (doc, s) = import_panel(&mut tx, &env, &fam, "own-value", &panel).await?;
    assert_eq!((s.accepted, s.queued, s.skipped), (2, 0, 4), "{s:?}");
    assert_eq!(
        s.reasons,
        reasons(&[
            ("skip:component_no_value", 2),
            ("skip:component_valuePeriod", 1),
            ("skip:component_valueSampledData", 1),
        ])
    );
    let rows = stored_values(&mut tx, p).await?;
    assert_eq!(rows.keys().map(String::as_str).collect::<Vec<_>>(), ["", "component0"]);
    assert!(items(&mut tx, doc, None).await?.is_empty());
    Ok(())
}

/// A heading whose results arrive as their own resources still names a component it could not read.
#[tokio::test]
async fn a_panel_heading_names_its_absent_component() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut panel = lab_panel(
        "synthetic-heading",
        vec![json!({"code": lab_coded("2160-0"), "dataAbsentReason": {"text": "Muestra hemolizada"}})],
    );
    panel["hasMember"] = json!([{"reference": "Observation/synthetic-elsewhere"}]);
    let (_, s) = import_panel(&mut tx, &env, &fam, "heading", &panel).await?;
    assert_eq!((s.accepted, s.queued, s.skipped), (0, 0, 2), "{s:?}");
    assert_eq!(
        s.reasons,
        reasons(&[("skip:component_absent", 1), ("skip:panel_grouping", 1)])
    );
    Ok(())
}

/// Control: a panel with no value anywhere is one review item that holds the whole resource, so no
/// component is counted a second time as a skip.
#[tokio::test]
async fn a_panel_without_any_value_is_one_review_item() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let absent = |loinc: &str| json!({"code": lab_coded(loinc), "dataAbsentReason": {"text": "Muestra hemolizada"}});
    let panel = lab_panel("synthetic-absent", vec![absent("2345-7"), absent("2160-0")]);
    let (doc, s) = import_panel(&mut tx, &env, &fam, "absent", &panel).await?;
    assert_eq!((s.accepted, s.queued, s.skipped), (0, 1, 0), "{s:?}");
    let held = items(&mut tx, doc, Some("fhir_unmapped")).await?;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].payload["resource"]["component"], panel["component"]);
    Ok(())
}

/// One result with no component: `value` is the part that holds its value, empty for none.
fn single(id: &str, loinc: &str, value: Value) -> Value {
    let mut one = lab_panel(id, vec![]);
    one["code"] = lab_coded(loinc);
    if let (Some(to), Value::Object(from)) = (one.as_object_mut(), value) {
        to.extend(from);
    }
    one
}

fn titre(id: &str, denominator: i64) -> Value {
    let value = json!({"valueRatio": {"numerator": {"value": 1}, "denominator": {"value": denominator}}});
    single(id, "5048-4", value)
}

/// A range waits in review for one reason: it is a range. A unit or a missing end adds no second one.
#[tokio::test]
async fn a_range_waits_for_one_reason() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    for (id, range, printed) in [
        (
            "unit",
            json!({"low": ucum_int(5, "mg/L"), "high": ucum_int(10, "mg/L")}),
            "5 - 10 mg/L",
        ),
        ("no-unit", json!({"low": {"value": 5}, "high": {"value": 10}}), "5 - 10"),
        ("no-high", json!({"low": ucum_int(5, "mg/L")}), "5 mg/L - ?"),
        ("no-low", json!({"high": ucum_int(10, "mg/L")}), "? - 10 mg/L"),
    ] {
        let sent = single(&format!("synthetic-range-{id}"), "1988-5", json!({"valueRange": range}));
        let (doc, s) = import_panel(&mut tx, &env, &fam, id, &sent).await?;
        assert_eq!((s.accepted, s.queued, s.skipped), (0, 1, 0), "{id}: {s:?}");
        let held = items(&mut tx, doc, None).await?;
        assert_eq!(held.len(), 1, "{id}");
        assert_eq!(held[0].payload["observation"]["printed_value"], printed, "{id}");
        assert_eq!(held[0].reasons, ["value_is_range"], "{id}");
        assert_eq!(s.reasons, reasons(&[("value_is_range", 1)]), "{id}");
    }
    Ok(())
}

/// The review item an older version made of `sent`, whose value it could not read: the item this
/// version makes of the same result without its value, holding `sent` as received.
async fn held_by_an_older_version(
    conn: &mut PgConnection,
    env: &Env,
    fam: &ownhealth_core::demo::Family,
    sent: &Value,
) -> anyhow::Result<Uuid> {
    let mut unread = sent.clone();
    let mut value = Map::new();
    for key in ["valueRatio", "valueRange"] {
        if let Some(v) = unread.as_object_mut().and_then(|o| o.shift_remove(key)) {
            value.insert(key.into(), v);
        }
    }
    let export = format!("older-{}", sent["id"].as_str().unwrap_or_default());
    let (doc, s) = import_panel(&mut *conn, env, fam, &export, &unread).await?;
    anyhow::ensure!((s.accepted, s.queued, s.skipped) == (0, 1, 0), "{s:?}");
    let held = items(&mut *conn, doc, Some("fhir_unmapped")).await?;
    anyhow::ensure!(held.len() == 1, "one unreadable item");
    sqlx::query(
        "update review_item set payload = jsonb_set(payload, '{resource}', (payload->'resource') || $2) where id = $1",
    )
    .bind(held[0].id)
    .bind(Value::Object(value))
    .execute(conn)
    .await?;
    Ok(held[0].id)
}

/// A result that an older version left as an unreadable item stays there until a person decides: sent
/// again, the same or changed, it is counted as known and the item keeps it. Once the item is
/// dismissed, the next file brings the result in.
#[tokio::test]
async fn an_open_unreadable_item_keeps_its_result_until_a_person_decides() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let sent = titre("synthetic-old-titre", 160);
    let old = held_by_an_older_version(&mut tx, &env, &fam, &sent).await?;
    for (export, again) in [("same", &sent), ("changed", &titre("synthetic-old-titre", 320))] {
        let (doc, s) = import_panel(&mut tx, &env, &fam, export, again).await?;
        assert_eq!((s.accepted, s.queued, s.skipped), (0, 0, 1), "{export}: {s:?}");
        assert!(items(&mut tx, doc, None).await?.is_empty(), "{export}");
        let held = review::get_item(&mut tx, old).await?.expect("the old item");
        assert_eq!(held.status, "open", "{export}");
        assert_eq!(held.payload["resource"]["valueRatio"], sent["valueRatio"], "{export}");
    }
    review::dismiss(&mut tx, old, fam.user("alex"), Some("synthetic")).await?;
    let (_, s) = import_panel(&mut tx, &env, &fam, "after", &sent).await?;
    assert_eq!((s.accepted, s.queued, s.skipped), (1, 0, 0), "{s:?}");
    let rows = stored_values(&mut tx, fam.profile("alex")).await?;
    assert_eq!(rows[""].0, "1:160");
    Ok(())
}

/// A panel first sent with no value, then with both: the two values are stored at once. The item that
/// holds the empty panel neither blocks them nor turns them into conflicts.
#[tokio::test]
async fn an_empty_panel_that_waits_does_not_hold_its_later_values() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let absent = |loinc: &str| json!({"code": lab_coded(loinc), "dataAbsentReason": {"text": "Pendiente"}});
    let measured =
        |loinc: &str, value: i64| json!({"code": lab_coded(loinc), "valueQuantity": ucum_int(value, "mg/dL")});
    let empty = lab_panel("synthetic-refreshed", vec![absent("2345-7"), absent("2093-3")]);
    let (first, s) = import_panel(&mut tx, &env, &fam, "empty", &empty).await?;
    assert_eq!((s.accepted, s.queued, s.skipped), (0, 1, 0), "{s:?}");
    let full = lab_panel(
        "synthetic-refreshed",
        vec![measured("2345-7", 94), measured("2093-3", 180)],
    );
    let (_, s) = import_panel(&mut tx, &env, &fam, "full", &full).await?;
    assert_eq!((s.accepted, s.queued, s.skipped), (2, 0, 0), "{s:?}");
    let rows = stored_values(&mut tx, fam.profile("alex")).await?;
    assert_eq!(rows["component0"].0, "94");
    assert_eq!(rows["component1"].0, "180");
    let held = items(&mut tx, first, None).await?;
    assert_eq!(held.len(), 1);
    let old = review::get_item(&mut tx, held[0].id).await?.expect("the old item");
    assert_eq!(old.status, "open");
    Ok(())
}
