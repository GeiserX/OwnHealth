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
    let current_sql = format!(
        "select f.id, f.supersedes, f.fhir from {table} f join src s on f.src_id = s.id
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

#[tokio::test]
async fn edited_shared_family_review_matches_reimports_against_the_latest_received_resource() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let issuer = "urn:synthetic-lab-a";
    let v1 = json!({
        "resourceType": "FamilyMemberHistory", "id": "synthetic-fmh-1", "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": ownhealth_core::family::ROLE_CODE, "code": "GGRFTH"}]},
        "deceasedDate": "1951",
        "meta": {"tag": [{"system": ownhealth_core::family::ancestors::FHIR_TAG, "code": "shared"}]}
    });
    let actor = fam.user("alex");
    let first = hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-v1", issuer, &v1).await?;
    let created = review::accept(&mut tx, first.id, actor, None).await?;
    let [link] = created.as_slice() else {
        anyhow::bail!("expected one shared family member, got {created:?}");
    };

    let mut v2 = v1.clone();
    v2["deceasedDate"] = json!("1954");
    let second = hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-v2", issuer, &v2).await?;
    let edits = json!({"notes": "Verified against the fictional register."});
    assert_eq!(
        review::accept(&mut tx, second.id, actor, Some(&edits)).await?,
        vec![*link]
    );
    let member = ownhealth_core::family::get(&mut tx, *link)
        .await?
        .expect("accepted ancestor link");
    assert_eq!(
        member.notes.as_deref(),
        Some("Verified against the fictional register.")
    );
    let revision = member.ancestor_revision.expect("shared revision");

    let mut outcomes = Vec::new();
    // Check both re-imports against the same edited version.
    for (export, resource) in [("synthetic-v2-repeat", &v2), ("synthetic-v1-repeat", &v1)] {
        let item = hold_reviewed_resource(&mut tx, &env, &fam, export, issuer, resource).await?;
        let mut approval = sqlx::Connection::begin(&mut *tx).await?;
        outcomes.push(review::accept(&mut approval, item.id, actor, None).await?);
        approval.rollback().await?;
    }
    assert_eq!(
        outcomes,
        [vec![], vec![*link]],
        "current v2 is unchanged and stale v1 is changed"
    );
    let received: Value = sqlx::query_scalar("select received_fhir from family_ancestor_revision where id = $1")
        .bind(revision)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(received, v2);
    Ok(())
}

/// A shared relative's received resource only ever comes from the issuer whose file created it: a
/// file from another issuer with the same resource and other facts adds its own relative, so a
/// repeat from the first issuer still matches what that issuer sent.
#[tokio::test]
async fn another_issuers_resource_never_becomes_a_shared_relatives_received_version() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let actor = fam.user("alex");
    let v1 = json!({
        "resourceType":"FamilyMemberHistory", "id":"synthetic-fmh-issuers", "status":"completed",
        "patient":{"reference":"Patient/alex-rivera"},
        "relationship":{"coding":[{"system":ownhealth_core::family::ROLE_CODE,"code":"GGRFTH"}]},
        "deceasedDate":"1951",
        "meta":{"tag":[{"system":ownhealth_core::family::ancestors::FHIR_TAG,"code":"shared"}]}
    });
    let first = hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-a", "urn:synthetic-issuer-a", &v1).await?;
    let link = review::accept(&mut tx, first.id, actor, None).await?[0];
    let ancestor = ownhealth_core::family::get(&mut tx, link)
        .await?
        .and_then(|row| row.ancestor_id)
        .expect("shared relative");

    let mut other = v1.clone();
    other["deceasedDate"] = json!("1960");
    let second = hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-b", "urn:synthetic-issuer-b", &other).await?;
    let added = review::accept(&mut tx, second.id, actor, None).await?;
    assert_eq!(added.len(), 1);
    assert_ne!(
        added[0], link,
        "the other issuer's file corrected the first issuer's relative"
    );
    let received: Value = sqlx::query_scalar(
        "select r.received_fhir from family_ancestor a join family_ancestor_revision r on r.id = a.revision_id
         where a.id = $1",
    )
    .bind(ancestor)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(received, v1);

    let repeat =
        hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-a-repeat", "urn:synthetic-issuer-a", &v1).await?;
    assert!(
        review::accept(&mut tx, repeat.id, actor, None).await?.is_empty(),
        "the first issuer's repeat is unchanged"
    );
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
        ownhealth_ingest_structured::fhir::import_read(conn, &file, &profile, doc, card, "SMART Health Card", None)
            .await?;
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

/// A file of two cards: card A, from issuer A, shares a relative; card B, from issuer B, holds no
/// family history. A later file from issuer B with the same resource id and other facts is B's own
/// relative, never a change to the relative card A shared, and a repeat of card A stays a duplicate.
#[tokio::test]
async fn each_card_of_a_file_keeps_its_own_issuer_for_the_relatives_it_shares() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (issuer_a, issuer_b) = ("urn:synthetic-card-issuer-a", "urn:synthetic-card-issuer-b");
    let relative = shared_card_relative("1951");
    let card_a = issued_bundle(&mut tx, &fam, issuer_a, &[&relative]).await?;
    let card_b = issued_bundle(&mut tx, &fam, issuer_b, &[]).await?;
    let cards = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        b"synthetic cards",
        "cards.json",
        JSON,
    )
    .await?;
    assert_eq!(import_card(&mut tx, &fam, cards, "shc-a", &card_a).await?.accepted, 1);
    import_card(&mut tx, &fam, cards, "shc-b", &card_b).await?;
    let alex = fam.profile("alex");
    let link = ownhealth_core::family::list(&mut tx, alex, true)
        .await?
        .pop()
        .expect("card A's relative");

    let from_b = issued_bundle(&mut tx, &fam, issuer_b, &[&shared_card_relative("1960")]).await?;
    let file = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &serde_json::to_vec(&from_b)?,
        "issuer-b.json",
        JSON,
    )
    .await?;
    let summary = import_fhir(&mut tx, &env.blobs, file).await?;
    let supersedes: Vec<Value> = items(&mut tx, file, None)
        .await?
        .iter()
        .map(|item| item.payload["supersedes"].clone())
        .collect();
    assert!(
        !supersedes.contains(&json!(link.id)),
        "issuer B's file would change the relative card A shared: {summary:?}"
    );
    let unchanged = ownhealth_core::family::get(&mut tx, link.id)
        .await?
        .expect("card A's relative");
    assert_eq!(unchanged.ancestor_revision, link.ancestor_revision);
    assert_eq!(unchanged.death_date.as_deref(), Some("1951"));

    let repeat = import_card(&mut tx, &fam, cards, "shc-a", &card_a).await?;
    assert_eq!(
        (repeat.accepted, repeat.queued, repeat.reasons.get("duplicate")),
        (0, 0, Some(&1)),
        "{repeat:?}"
    );
    Ok(())
}

/// A shared relative's later revisions may hold another source's resource or none at all. A repeat
/// of card A compares with what card A's issuer last sent for that resource, so it stays a duplicate.
#[tokio::test]
async fn a_repeat_compares_with_what_its_own_issuer_last_sent() -> R {
    use ownhealth_core::family::{self, ancestors};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let actor = fam.user("alex");
    let relative = shared_card_relative("1951");
    let card_a = issued_bundle(&mut tx, &fam, "urn:synthetic-card-issuer-a", &[&relative]).await?;
    let cards = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        b"synthetic cards",
        "cards.json",
        JSON,
    )
    .await?;
    assert_eq!(import_card(&mut tx, &fam, cards, "shc-a", &card_a).await?.accepted, 1);
    let alex = fam.profile("alex");
    let row = family::list(&mut tx, alex, true)
        .await?
        .pop()
        .expect("card A's relative");

    // Another file's source sends a different resource with the same id, then a person corrects
    // the relative without sending any.
    let other = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        b"synthetic other",
        "other.json",
        JSON,
    )
    .await?;
    let source = SrcIn {
        profile_id: Some(alex),
        document_id: Some(other),
        import_ref: Some("synthetic-other/FamilyMemberHistory/synthetic-card-relative".into()),
        actor_kind: "user".into(),
        actor_id: Some(actor),
        ..SrcIn::new("fhir_import")
    };
    let mut received = family::MemberIn::new(alex, &row.relationship);
    received.deceased = true;
    received.death_date = Some("1960".into());
    received.fhir = Some(shared_card_relative("1960"));
    ancestors::correct_from(
        &mut tx,
        &row,
        &received,
        actor,
        &SrcRef::New(source),
        "updated at the source",
    )
    .await?;
    let row = family::get(&mut tx, row.id).await?.expect("corrected relative");
    let mut noted = family::MemberIn::new(alex, &row.relationship);
    noted.notes = Some("Checked against a fictional register".into());
    ancestors::correct(&mut tx, &row, &noted, actor).await?;

    let repeat = import_card(&mut tx, &fam, cards, "shc-a", &card_a).await?;
    assert_eq!(
        (repeat.accepted, repeat.queued, repeat.reasons.get("duplicate")),
        (0, 0, Some(&1)),
        "card A's repeat was compared with another source's resource: {repeat:?}"
    );
    Ok(())
}

#[tokio::test]
async fn manual_shared_corrections_keep_the_latest_received_fhir_version() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let actor = fam.user("alex");
    let issuer = "urn:synthetic-version-test";
    let v1 = json!({
        "resourceType":"FamilyMemberHistory", "id":"synthetic-fmh", "status":"completed",
        "patient":{"reference":"Patient/alex-rivera"},
        "relationship":{"coding":[{"system":ownhealth_core::family::ROLE_CODE,"code":"GGRFTH"}]},
        "deceasedDate":"1951",
        "meta":{"tag":[{"system":ownhealth_core::family::ancestors::FHIR_TAG,"code":"shared"}]}
    });
    let mut v2 = v1.clone();
    v2["deceasedDate"] = json!("1954");
    let first = hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-v1", issuer, &v1).await?;
    let link = review::accept(&mut tx, first.id, actor, None).await?[0];
    let second = hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-v2", issuer, &v2).await?;
    assert_eq!(review::accept(&mut tx, second.id, actor, None).await?, vec![link]);
    let current = ownhealth_core::family::get(&mut tx, link)
        .await?
        .expect("shared member");
    let mut manual = ownhealth_core::family::MemberIn::new(current.profile_id, &current.relationship);
    manual.notes = Some("Manually checked the fictional register".into());
    ownhealth_core::family::ancestors::correct(&mut tx, &current, &manual, actor).await?;
    let repeat = hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-v2-repeat", issuer, &v2).await?;
    assert!(
        review::accept(&mut tx, repeat.id, actor, None).await?.is_empty(),
        "already received v2"
    );
    Ok(())
}

#[tokio::test]
async fn a_held_fhir_update_cannot_overwrite_a_newer_shared_correction() -> R {
    use ownhealth_core::{documents::NewDocument, family};

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let actor = fam.user("alex");
    let profile = fam.profile("alex");
    let patient = ownhealth_core::access::get_profile(&mut tx, profile)
        .await?
        .expect("synthetic patient");
    let make = |date| {
        json!({
            "resourceType":"Bundle", "type":"collection", "id":"synthetic-registry",
            "entry":[{"resource":{"resourceType":"Patient","id":"alex-rivera",
                "name":[{"text":patient.display_name}],"birthDate":patient.birth_date}},
                {"resource":{
                    "resourceType":"FamilyMemberHistory","id":"synthetic-register-entry","status":"completed",
                    "patient":{"reference":"Patient/alex-rivera"},"deceasedDate":date,
                    "relationship":{"coding":[{"system":family::ROLE_CODE,"code":"GGRFTH"}]},
                    "meta":{"tag":[{"system":family::ancestors::FHIR_TAG,"code":"shared"}]}
                }}]
        })
    };
    let mut docs = Vec::new();
    for date in ["1951", "1954"] {
        let bytes = serde_json::to_vec(&make(date))?;
        let sha = env
            .blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile), &bytes)?;
        let doc = ownhealth_core::documents::create_document(
            &mut tx,
            &NewDocument::upload(
                fam.household_id,
                Some(profile),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            ),
        )
        .await?
        .id;
        import_fhir(&mut tx, &env.blobs, doc).await?;
        docs.push(doc);
    }
    let held = items(&mut tx, docs[1], None).await?;
    let item = held
        .iter()
        .find(|item| item.payload["projection"] == "family_member")
        .expect("held family update");
    let current = family::list(&mut tx, profile, true)
        .await?
        .pop()
        .expect("initial shared member");
    let mut corrected = family::MemberIn::new(profile, &current.relationship);
    corrected.notes = Some("Direct correction made after the update arrived".into());
    family::ancestors::correct(&mut tx, &current, &corrected, actor).await?;
    let outcome = review::accept(&mut tx, item.id, actor, None).await;
    assert!(
        matches!(outcome, Err(ownhealth_core::Error::Lifecycle(_))),
        "{outcome:?}"
    );
    Ok(())
}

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
    let [link] = first.as_slice() else {
        anyhow::bail!("expected one shared ancestor, got {first:?}");
    };
    let row = ownhealth_core::family::get(&mut tx, *link)
        .await?
        .expect("shared ancestor");
    assert_eq!(row.death_age, Some(80));

    let update = hold_reviewed_resource(&mut tx, &env, &fam, "synthetic-age-next", issuer, &resource).await?;
    let edits = json!({"born_year":1901});
    assert_eq!(
        review::accept(&mut tx, update.id, actor, Some(&edits)).await?,
        vec![*link]
    );
    let corrected = ownhealth_core::family::get(&mut tx, *link)
        .await?
        .expect("shared ancestor");
    assert_eq!(corrected.born_date.as_deref(), Some("1901"));
    assert_eq!(corrected.death_age, None);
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
    let (parent, fhir): (Uuid, Value) = sqlx::query_as("select supersedes, fhir from observation where id = $1")
        .bind(newer)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!((parent, fhir), (fixed, changed));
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
async fn held_fhir_shared_ancestor_normalizes_deceased_before_shared_check_on_notes_edit() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let reviewer = fam.user("alex");
    let profile = fam.profile("alex");

    // Isolates the early `member.normalized()?` call in `accept_family_item`: `deceased` starts
    // false while `death_age` is set, and the resource carries the shared-ancestor tag. Without
    // early normalization before `shared_import`, `accept_family_item` takes `family::add` and
    // leaves `ancestor_id` null instead of creating a shared ancestor.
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
    assert!(
        ancestor_id.is_some(),
        "expected shared ancestor to be created when early normalization sets deceased=true"
    );
    Ok(())
}

/// The database as migration 1391 left it (no bundle issuers, no received sources), then the upgrade.
async fn upgrade_from_1391(pool: &sqlx::PgPool) -> R {
    sqlx::raw_sql(
        "drop function if exists fhir_source_issuer(uuid, text);
         drop function if exists fhir_same_bundle(uuid, text, text);
         drop function if exists fhir_legacy_card_issuer(uuid, text);
         drop table fhir_bundle_issuer;
         alter table family_ancestor_revision drop column received_src_id;
         delete from schema_migrations where version = 1393",
    )
    .execute(pool)
    .await?;
    let applied = ownhealth_core::migrate::migrate(pool, &ownhealth_core::migrate::embedded()?).await?;
    assert_eq!(applied, vec![1393]);
    Ok(())
}

/// A file imported before migration 1393 whose only stored reference is a resource held without a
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

    upgrade_from_1391(&env.db.pool).await?;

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

/// A shared relative's revisions stored before migration 1393 do not say who sent their received
/// resource. The upgrade keeps each resource with no source rather than guess or drop it, even when
/// the link that imported it is gone, and a later file from another issuer with the same resource id
/// waits for a person instead of adding a second relative.
#[tokio::test]
async fn the_upgrade_keeps_unattributed_received_resources_and_sends_their_matches_to_review() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let relative = |id: &str, died: &str| {
        let mut r = shared_card_relative(died);
        r["id"] = json!(id);
        r
    };
    let (gone, kept) = (relative("synthetic-gone", "1940"), relative("synthetic-kept", "1951"));
    let from_a = issued_bundle(&mut tx, &fam, "urn:synthetic-issuer-a", &[&gone, &kept]).await?;
    let file = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &serde_json::to_vec(&from_a)?,
        "a.json",
        JSON,
    )
    .await?;
    assert_eq!(import_fhir(&mut tx, &env.blobs, file).await?.accepted, 2);
    let ancestor_of = |rows: &[ownhealth_core::family::Member], died: &str| {
        rows.iter()
            .find(|row| row.death_date.as_deref() == Some(died))
            .map(|row| (row.id, row.ancestor_id.expect("shared")))
            .expect("relative")
    };
    let rows = ownhealth_core::family::list(&mut tx, alex, true).await?;
    let ((gone_link, gone_ancestor), (_, kept_ancestor)) = (ancestor_of(&rows, "1940"), ancestor_of(&rows, "1951"));
    // The link that imported one relative is gone, as when its profile was deleted.
    sqlx::raw_sql("alter table family_member disable trigger family_member_lifecycle")
        .execute(&mut *tx)
        .await?;
    sqlx::query("delete from family_member where id = $1")
        .bind(gone_link)
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql("alter table family_member enable trigger family_member_lifecycle")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    upgrade_from_1391(&env.db.pool).await?;
    for (ancestor, resource) in [(gone_ancestor, &gone), (kept_ancestor, &kept)] {
        let (received, source): (Option<Value>, Option<String>) = sqlx::query_as(
            "select r.received_fhir, r.received_src_id from family_ancestor a
             join family_ancestor_revision r on r.id = a.revision_id where a.id = $1",
        )
        .bind(ancestor)
        .fetch_one(&env.db.pool)
        .await?;
        assert_eq!(
            received.as_ref(),
            Some(resource),
            "the upgrade dropped a received resource"
        );
        assert_eq!(source, None);
    }

    let mut tx = env.tx().await?;
    let from_b = issued_bundle(
        &mut tx,
        &fam,
        "urn:synthetic-issuer-b",
        &[&relative("synthetic-kept", "1960")],
    )
    .await?;
    let file = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &serde_json::to_vec(&from_b)?,
        "b.json",
        JSON,
    )
    .await?;
    let summary = import_fhir(&mut tx, &env.blobs, file).await?;
    assert_eq!(
        (summary.accepted, summary.queued),
        (0, 1),
        "a second relative was added beside one whose issuer is unknown: {summary:?}"
    );
    let held = items(&mut tx, file, Some("fhir_unmapped")).await?;
    let checks = held[0].payload["checks"].as_array().cloned().unwrap_or_default();
    assert!(
        checks.iter().any(|c| c["name"] == "issuer_unknown" && c["ok"] == false),
        "{checks:?}"
    );
    assert!(held[0].payload["supersedes"].is_null());
    Ok(())
}

/// The bundle keys of `doc`, with their issuers.
async fn bundle_issuers(pool: &sqlx::PgPool, doc: Uuid) -> anyhow::Result<Vec<(String, Option<String>)>> {
    Ok(
        sqlx::query_as("select bundle_key, issuer from fhir_bundle_issuer where document_id = $1 order by bundle_key")
            .bind(doc)
            .fetch_all(pool)
            .await?,
    )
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

/// A relative kept on the profile, not shared: what a database before migration 1393 can hold.
fn legacy_relative(died: &str) -> Value {
    let mut relative = shared_card_relative(died);
    relative.as_object_mut().expect("the relative").shift_remove("meta");
    relative["id"] = json!("synthetic-legacy-relative");
    relative
}

/// A FHIR file imported before migration 1393 keeps the issuer its document recorded, as the
/// released code read it: a new file from the same issuer with the same observation and relative is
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
    upgrade_from_1391(&env.db.pool).await?;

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
/// against a resource whose id is `<id>`. A file of such a panel alone, imported before migration
/// 1393, keeps its document's issuer: each row of a changed panel from the same issuer names the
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
    upgrade_from_1391(&env.db.pool).await?;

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

/// Released importers took a Bundle.id of any length. A file with a 4,112-byte Bundle.id imports and
/// upgrades, and a later file from the same issuer still finds its observation.
#[tokio::test]
async fn a_long_bundle_id_imports_and_upgrades_and_keeps_its_issuer() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let issuer = "urn:synthetic-long-bundle";
    let a1c = ips_resource("alex-rivera-hba1c")?;
    let mut bundle = issued_bundle(&mut tx, &fam, issuer, &[&a1c]).await?;
    bundle["id"] = json!(long_id("l", 4112));
    let (doc, summary) = import_file(&mut tx, &env, &fam, &bundle, "long.json").await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    let a1c_id: Uuid = sqlx::query_scalar("select id from observation where profile_id = $1 and loinc = '4548-4'")
        .bind(fam.profile("alex"))
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    assert_eq!(bundle_issuers(&env.db.pool, doc).await?.len(), 1);
    upgrade_from_1391(&env.db.pool).await?;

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
/// approved: the reviewed bundle's key ends where the resource's own id begins, so approving the
/// correction replaces the version it corrects instead of adding a second current one.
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
/// from the link before migration 1393 is the item already open when a pull of the same bytes, or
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
    upgrade_from_1391(&env.db.pool).await?;

    let mut tx = env.tx().await?;
    for (doc, bundle) in docs.iter().zip([&issued, &anonymous]) {
        let pulled = import_card(&mut tx, &fam, *doc, "doc-0123456789ab", bundle).await?;
        assert_eq!(
            (pulled.queued, pulled.reasons.get("duplicate").copied()),
            (0, Some(1)),
            "the pull opened a second item for what the link holds: {pulled:?}"
        );
    }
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
