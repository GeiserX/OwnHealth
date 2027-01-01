//! Issue 644: a person approves an update from an assistant's file, and the stored record it updates carries a
//! sensitive label that this person may not read. The update keeps the label and takes the place of that record. The
//! answer is the one of a record without a label. Synthetic Rivera family only.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app};
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::documents::import_transfer::{BeginImport, ImportKind, TransferAccess, append, begin, queue};
use ownhealth_core::jobs::{JobContext, run_one};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const LABEL: &str = "mental_health";
const ISSUER: &str = "urn:labnorte";

/// A kind of record an assistant's file can update.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Result,
    Condition,
    Relative,
    Dose,
}

const KINDS: [Kind; 4] = [Kind::Result, Kind::Condition, Kind::Relative, Kind::Dose];

impl Kind {
    fn table(self) -> &'static str {
        match self {
            Kind::Result => "observation",
            Kind::Condition => "condition",
            Kind::Relative => "family_member",
            Kind::Dose => "dose_event",
        }
    }

    /// The list a person reads these records in.
    fn list(self) -> &'static str {
        match self {
            Kind::Result => "/profiles/alex/observations",
            Kind::Condition => "/profiles/alex/records/condition",
            Kind::Relative => "/profiles/alex/family",
            Kind::Dose => "/profiles/alex/dose-events",
        }
    }

    /// The resource as first sent, or as its source sends it later.
    fn resource(self, updated: bool) -> Value {
        let patient = json!({"reference": "Patient/alex-rivera"});
        match self {
            Kind::Result => json!({
                "resourceType": "Observation", "id": "synthetic-a1c", "status": "final", "subject": patient,
                "category": [{"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "4548-4", "display": "Hemoglobin A1c"}]},
                "effectiveDateTime": "2026-05-12T09:00:00+02:00",
                "valueQuantity": {"value": if updated { 6.1 } else { 5.9 }, "unit": "%",
                    "system": "http://unitsofmeasure.org", "code": "%"},
            }),
            Kind::Condition => json!({
                "resourceType": "Condition", "id": "synthetic-condition", "subject": patient,
                "clinicalStatus": {"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
                "verificationStatus": {"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": "confirmed"}]},
                "code": {"coding": [{
                    "system": "http://snomed.info/sct", "code": "38341003", "display": "Hypertensive disorder"}]},
                "onsetDateTime": if updated { "2015-04" } else { "2015-03" },
            }),
            Kind::Relative => json!({
                "resourceType": "FamilyMemberHistory", "id": "synthetic-mother", "status": "completed",
                "patient": patient,
                "relationship": {"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MTH"}]},
                "bornDate": if updated { "1963" } else { "1962" },
            }),
            Kind::Dose => json!({
                "resourceType": "MedicationAdministration", "id": "synthetic-dose", "status": "completed",
                "subject": patient, "medicationCodeableConcept": {"text": "Synthetic medicine"},
                "effectiveDateTime": "2026-03-02T08:20:00Z",
                "dosage": {"dose": {"value": 1, "unit": if updated { "capsule" } else { "tablet" }}},
            }),
        }
    }

    /// What only the updated record says in its list.
    fn marker(self) -> &'static str {
        match self {
            Kind::Result => "6.1",
            Kind::Condition => "2015-04",
            Kind::Relative => "\"born_year\":1963",
            Kind::Dose => "capsule",
        }
    }
}

const REVIEWER: [&str; 3] = ["read:summary", "read:labs", "read:records"];

/// Sam reviews for Alex as a caregiver with `categories`.
async fn grant_sam(a: &App, categories: &[&str]) -> R {
    let categories: Vec<String> = categories.iter().map(|c| c.to_string()).collect();
    sqlx::query("update profile_grant set role = 'caregiver', categories = $3 where profile_id = $1 and user_id = $2")
        .bind(a.family.profile("alex"))
        .bind(a.family.user("sam"))
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// An agent of Alex that may not read sensitive records.
async fn agent(a: &App) -> anyhow::Result<Uuid> {
    let mut c = a.conn().await?;
    let scopes = REVIEWER.iter().chain(&["write:propose"]);
    Ok(create_token(
        &mut c,
        &TokenIn {
            user_id: a.family.user("alex"),
            label: "Synthetic assistant",
            profile_ids: vec![a.family.profile("alex")],
            scopes: scopes.map(|s| s.to_string()).collect(),
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?
    .id)
}

/// The assistant sends `resources` of `issuer` in a file, Alex lets the file in, and the import runs.
async fn send(a: &App, token: Uuid, issuer: &str, bundle: &str, resources: &[Value]) -> anyhow::Result<Uuid> {
    let patient = json!({"resourceType": "Patient", "id": "alex-rivera", "birthDate": "1979-05-14",
        "identifier": [{"system": issuer, "value": "synthetic-alex"}],
        "name": [{"family": "Rivera", "given": ["Alex"]}]});
    let entry: Vec<Value> = std::iter::once(&patient)
        .chain(resources)
        .map(|r| json!({"resource": r}))
        .collect();
    let bytes =
        serde_json::to_vec(&json!({"resourceType": "Bundle", "id": bundle, "type": "collection", "entry": entry}))?;
    let sha: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    let mut tx = a.rt.pool.begin().await?;
    let access = TransferAccess::for_token(&mut tx, token, a.family.profile("alex")).await?;
    let file = BeginImport {
        kind: ImportKind::Document,
        filename: "synthetic.json",
        bytes: i64::try_from(bytes.len())?,
        sha256: &sha,
        timezone: None,
    };
    let staged = begin(&mut tx, &a.rt.blobs, &access, file).await?;
    append(&mut tx, &a.rt.blobs, &access, staged.upload_id, 0, &bytes).await?;
    let queued = queue(&mut tx, &a.rt.blobs, &access, staged.upload_id).await?;
    tx.commit().await?;
    let uri = format!("/review/{}/accept", queued.proposal_id);
    let (status, answer) = a.post("alex", &uri, Some(json!({}))).await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let job = run_one(&ctx, "core", Some(&["import.fhir_bundle".into()]))
        .await?
        .expect("the approval queued the import");
    let (state, summary): (String, Value) = sqlx::query_as("select state, result from job where id = $1")
        .bind(job.id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done", "{summary}");
    assert_eq!(summary["queued"], json!(resources.len()), "{summary}");
    Ok(serde_json::from_value(summary["document_id"].clone())?)
}

/// The open cards of `document`, in the order of the file.
async fn cards(a: &App, document: Uuid) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select id from review_item where document_id = $1 and status = 'open' order by payload->>'json_pointer'",
    )
    .bind(document)
    .fetch_all(&a.rt.pool)
    .await?)
}

/// A household in which Sam reviews for Alex without the right to sensitive records, and an agent of Alex.
async fn household() -> anyhow::Result<(App, Uuid)> {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    grant_sam(&a, &REVIEWER).await?;
    let token = agent(&a).await?;
    Ok((a, token))
}

/// A record from a file that is on file now.
#[derive(Debug, sqlx::FromRow)]
struct Stored {
    id: Uuid,
    supersedes: Option<Uuid>,
    sensitivity: Vec<String>,
}

async fn current(a: &App, kind: Kind) -> anyhow::Result<Vec<Stored>> {
    let sql = format!(
        "select f.id, f.supersedes, f.sensitivity from {} f join src s on s.id = f.src_id \
         where f.profile_id = $1 and f.status = 'current' and s.kind = 'fhir_import' order by f.recorded_at, f.id",
        kind.table()
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(a.family.profile("alex"))
        .fetch_all(&a.rt.pool)
        .await?)
}

/// The whole stored row without what a later version or a withdrawal changes, and its status.
async fn row(a: &App, kind: Kind, id: Uuid) -> anyhow::Result<(Value, String)> {
    let sql = format!(
        "select to_jsonb(f) - 'status' - 'status_reason' - 'superseded_at', f.status from {} f where f.id = $1",
        kind.table()
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&a.rt.pool)
        .await?)
}

/// Alex, who reads everything, approved a first file with `kinds`. Returns the file and the stored records.
async fn first_file(a: &App, token: Uuid, kinds: &[Kind]) -> anyhow::Result<(Uuid, Vec<Uuid>)> {
    let resources: Vec<Value> = kinds.iter().map(|k| k.resource(false)).collect();
    let document = send(a, token, ISSUER, "first", &resources).await?;
    for card in cards(a, document).await? {
        done(a, "alex", &format!("/review/{card}/accept"), json!({})).await?;
    }
    let mut stored = Vec::new();
    for kind in kinds {
        let rows = current(a, *kind).await?;
        assert_eq!(rows.len(), 1, "{kind:?}: {rows:?}");
        stored.push(rows[0].id);
    }
    Ok((document, stored))
}

/// One record stored twice, as releases before this one did it, and both off file now. The older one comes first.
async fn stored_twice(a: &App, token: Uuid, kind: Kind) -> anyhow::Result<[Uuid; 2]> {
    let older = first_file(a, token, &[kind]).await?.1[0];
    set(a, kind, older, "status = 'superseded'").await?;
    let again = send(a, token, ISSUER, "again", &[kind.resource(false)]).await?;
    let card = cards(a, again).await?[0];
    done(a, "alex", &format!("/review/{card}/accept"), json!({})).await?;
    let rows = current(a, kind).await?;
    assert_eq!(rows.len(), 1, "{kind:?}: {rows:?}");
    assert_ne!(rows[0].id, older, "{kind:?}");
    assert_eq!(rows[0].supersedes, None, "{kind:?}");
    set(a, kind, rows[0].id, "status = 'superseded'").await?;
    Ok([older, rows[0].id])
}

/// A request that must succeed.
async fn done(a: &App, who: &str, uri: &str, body: Value) -> anyhow::Result<Value> {
    let (status, answer) = a.post(who, uri, Some(body)).await?;
    assert!(status.is_success(), "{uri}: {status} {answer}");
    Ok(answer)
}

/// Set one column of a stored row, past the triggers that keep it unchanged.
async fn set(a: &App, kind: Kind, id: Uuid, change: &str) -> R {
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    let sql = format!("update {} set {change} where id = $1", kind.table());
    let changed = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(id).execute(&mut *tx).await?;
    assert_eq!(changed.rows_affected(), 1, "{kind:?}");
    tx.commit().await?;
    Ok(())
}

async fn label(a: &App, kind: Kind, id: Uuid) -> R {
    set(a, kind, id, &format!("sensitivity = array['{LABEL}']")).await
}

/// Alex withdraws the record by hand.
async fn withdraw(a: &App, kind: Kind, id: Uuid) -> R {
    let body = json!({"reason": "entered by mistake"});
    let uri = match kind {
        Kind::Result => format!("/profiles/alex/observations/{id}/retract"),
        Kind::Condition => format!("/profiles/alex/records/condition/{id}/retract"),
        Kind::Dose => format!("/profiles/alex/dose-events/{id}/retract"),
        Kind::Relative => {
            let mut c = a.conn().await?;
            ownhealth_core::family::retract(&mut c, id, "entered by mistake").await?;
            return Ok(());
        }
    };
    done(a, "alex", &uri, body).await?;
    Ok(())
}

/// Alex corrects the record by hand. Returns the corrected version.
async fn correct(a: &App, kind: Kind, id: Uuid) -> anyhow::Result<Uuid> {
    let answer = match kind {
        Kind::Result => {
            let body = json!({"name": "Hemoglobin A1c", "value": "5.8", "unit": "%", "date": "2026-05-12",
                              "corrects": id, "reason": "typo"});
            done(a, "alex", "/profiles/alex/manual-observations", body).await?
        }
        Kind::Condition => {
            let body = json!({"text": "Hypertensive disorder", "onset": "2015-02-01", "reason": "typo"});
            let uri = format!("/profiles/alex/records/condition/{id}/correct");
            done(a, "alex", &uri, body).await?
        }
        Kind::Relative => {
            let body = json!({"relationship": "MTH", "born_year": 1961, "conditions": [], "reason": "typo"});
            let req = http::Request::put(format!("/profiles/alex/family/{id}"))
                .header(http::header::COOKIE, a.cookie("alex").await?)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body.to_string()))?;
            let (status, answer) = a.send(req).await?;
            assert_eq!(status, StatusCode::OK, "{answer}");
            answer
        }
        Kind::Dose => {
            let body = json!({"dose": 2, "note": "with food", "correction_reason": "typo"});
            done(a, "alex", &format!("/profiles/alex/dose-events/{id}/correct"), body).await?
        }
    };
    let corrected: Uuid = serde_json::from_value(answer["id"].clone())?;
    assert_ne!(corrected, id, "{kind:?}: {answer}");
    Ok(corrected)
}

/// The assistant sends `resource` of the issuer of the first file, and Sam approves its card.
async fn sam_approves(a: &App, token: Uuid, resource: Value, edits: Value) -> anyhow::Result<(String, Vec<Uuid>)> {
    sam_approves_from(a, token, ISSUER, resource, edits).await
}

/// The assistant sends `resource` of `issuer`, and Sam approves its card with `edits`. Returns the answer with every id replaced by
/// a word, so that two households can be compared, and the ids of what was stored.
async fn sam_approves_from(
    a: &App,
    token: Uuid,
    issuer: &str,
    resource: Value,
    edits: Value,
) -> anyhow::Result<(String, Vec<Uuid>)> {
    let document = send(a, token, issuer, "second", &[resource]).await?;
    let open = cards(a, document).await?;
    let [card] = open.as_slice() else {
        panic!("one card expected: {open:?}");
    };
    let (status, mut answer) = a
        .post("sam", &format!("/review/{card}/accept"), Some(json!({"edits": edits})))
        .await?;
    assert_ne!(status, StatusCode::NOT_FOUND, "Sam does not see the card: {answer}");
    let stored: Vec<Uuid> = answer
        .get("result_ids")
        .map(|ids| serde_json::from_value(ids.clone()))
        .transpose()?
        .unwrap_or_default();
    if status.is_success() {
        answer["id"] = json!("<card>");
        answer["result_ids"] = json!(vec!["<record>"; stored.len()]);
    }
    Ok((format!("{status} {answer}"), stored))
}

/// Sam approves one more file with the record as first sent. How many records that stores.
async fn a_second_copy(a: &App, token: Uuid, kind: Kind) -> anyhow::Result<usize> {
    let document = send(a, token, ISSUER, "third", &[kind.resource(false)]).await?;
    let card = cards(a, document).await?[0];
    let answer = done(a, "sam", &format!("/review/{card}/accept"), json!({})).await?;
    Ok(answer["result_ids"].as_array().expect("the stored records").len())
}

/// What is wrong once Sam approved the update: nothing when it is the only record from a file, comes after `follows`,
/// has the label, and shows in the list of Alex but not in Sam's.
async fn wrong(a: &App, kind: Kind, follows: Option<Uuid>) -> anyhow::Result<Vec<String>> {
    let mut found = Vec::new();
    let rows = current(a, kind).await?;
    match rows.as_slice() {
        [one] => {
            if one.supersedes != follows {
                found.push(format!("comes after {:?}, not {follows:?}", one.supersedes));
            }
            if one.sensitivity != [LABEL] {
                found.push(format!("labels {:?}", one.sensitivity));
            }
        }
        rows => found.push(format!("{} current records from a file", rows.len())),
    }
    for (who, expected) in [("alex", true), ("sam", false)] {
        let (status, list) = a.get(who, kind.list()).await?;
        assert_eq!(status, StatusCode::OK, "{list}");
        if list.to_string().contains(kind.marker()) != expected {
            found.push(format!("{who} reads the update: {}", !expected));
        }
    }
    Ok(found.into_iter().map(|fault| format!("{kind:?}: {fault}")).collect())
}

#[tokio::test]
async fn an_update_of_a_labelled_record_replaces_it_and_keeps_the_label() -> R {
    let mut found = Vec::new();
    for kind in KINDS {
        let (a, token) = household().await?;
        let old = first_file(&a, token, &[kind]).await?.1[0];
        label(&a, kind, old).await?;
        sam_approves(&a, token, kind.resource(true), Value::Null).await?;
        found.extend(wrong(&a, kind, Some(old)).await?);
        assert_eq!(row(&a, kind, old).await?.1, "superseded", "{kind:?}");
    }
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

/// Bulk accept takes results only.
#[tokio::test]
async fn an_update_of_a_labelled_result_keeps_the_label_in_a_bulk_accept() -> R {
    let mut answers = Vec::new();
    for labelled in [true, false] {
        let (a, token) = household().await?;
        let old = first_file(&a, token, &[Kind::Result]).await?.1[0];
        if labelled {
            label(&a, Kind::Result, old).await?;
        }
        let document = send(&a, token, ISSUER, "second", &[Kind::Result.resource(true)]).await?;
        let mut answer = done(&a, "sam", "/review/bulk-accept", json!({"document_id": document})).await?;
        if labelled {
            let found = wrong(&a, Kind::Result, Some(old)).await?;
            assert!(found.is_empty(), "{found:#?}");
        }
        let accepted = answer["accepted"].as_array().map_or(0, Vec::len);
        assert_eq!(accepted, 1, "{answer}");
        answer["accepted"] = json!(["<card>"]);
        answers.push(answer.to_string());
    }
    assert_eq!(answers[0], answers[1], "the answer tells of the label");
    Ok(())
}

#[tokio::test]
async fn an_update_of_a_withdrawn_labelled_record_keeps_the_label() -> R {
    let mut found = Vec::new();
    for kind in KINDS {
        let (a, token) = household().await?;
        let old = first_file(&a, token, &[kind]).await?.1[0];
        label(&a, kind, old).await?;
        withdraw(&a, kind, old).await?;
        sam_approves(&a, token, kind.resource(true), Value::Null).await?;
        // a health log entry that comes back is an entry of its own
        let follows = (kind != Kind::Dose).then_some(old);
        found.extend(wrong(&a, kind, follows).await?);
        assert_eq!(row(&a, kind, old).await?.1, "retracted", "{kind:?}");
    }
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

/// Only the corrected version has the label. Its source is the correction, which has no import reference, so the update
/// does not replace it, and takes its label over. A corrected dose is replaced.
#[tokio::test]
async fn an_update_of_a_record_corrected_by_hand_keeps_its_label() -> R {
    let mut found = Vec::new();
    for kind in KINDS {
        let (a, token) = household().await?;
        let old = first_file(&a, token, &[kind]).await?.1[0];
        let corrected = correct(&a, kind, old).await?;
        label(&a, kind, corrected).await?;
        sam_approves(&a, token, kind.resource(true), Value::Null).await?;
        // a health log entry corrected by hand still counts as the one its source sent
        let follows = (kind == Kind::Dose).then_some(corrected);
        found.extend(wrong(&a, kind, follows).await?);
    }
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

#[tokio::test]
async fn an_update_of_a_labelled_record_that_left_with_its_file_keeps_the_label() -> R {
    let mut found = Vec::new();
    for kind in KINDS {
        let (a, token) = household().await?;
        let (document, stored) = first_file(&a, token, &[kind]).await?;
        label(&a, kind, stored[0]).await?;
        let body = json!({"reason": "synthetic wrong file"});
        done(&a, "alex", &format!("/documents/{document}/retract"), body).await?;
        assert_eq!(row(&a, kind, stored[0]).await?.1, "retracted", "{kind:?}");
        sam_approves(&a, token, kind.resource(true), Value::Null).await?;
        found.extend(wrong(&a, kind, None).await?);
    }
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

/// The record was stored twice, and nothing says which of the two the update belongs to. It takes the labels of both.
#[tokio::test]
async fn an_update_that_fits_two_stored_records_takes_the_labels_of_both() -> R {
    let mut found = Vec::new();
    // two results on file, both open to the person who approves: neither is replaced
    for (labels, expected) in [
        (["{mental_health}", "{}"], vec![LABEL]),
        (["{}", "{mental_health}"], vec![LABEL]),
        (["{mental_health}", "{reproductive}"], vec![LABEL, "reproductive"]),
        (["{}", "{}"], vec![]),
    ] {
        let kind = Kind::Result;
        let (a, token) = household().await?;
        let ids = stored_twice(&a, token, kind).await?;
        for (id, labels) in ids.iter().zip(labels) {
            set(&a, kind, *id, &format!("status = 'current', sensitivity = '{labels}'")).await?;
        }
        let third = send(&a, token, ISSUER, "third", &[kind.resource(true)]).await?;
        let card = cards(&a, third).await?[0];
        done(&a, "alex", &format!("/review/{card}/accept"), json!({})).await?;
        let rows = current(&a, kind).await?;
        assert_eq!(rows.len(), 3, "{labels:?}: {rows:?}");
        let new = rows.iter().find(|r| !ids.contains(&r.id)).expect("the approved record");
        assert_eq!(new.supersedes, None, "{labels:?}: {rows:?}");
        let mut kept = new.sensitivity.clone();
        kept.sort();
        if kept != expected {
            found.push(format!("{labels:?}: the update has {kept:?}"));
        }
    }
    // two records that are both off file: the update comes back beside them
    for kind in KINDS {
        let (a, token) = household().await?;
        let ids = stored_twice(&a, token, kind).await?;
        label(&a, kind, ids[0]).await?;
        sam_approves(&a, token, kind.resource(true), Value::Null).await?;
        found.extend(wrong(&a, kind, None).await?);
    }
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

/// Two records are on file, and one of them is labelled. Nothing says which of them the update belongs to, so it is
/// stored beside both, with the label. That is the same for every reviewer: one who may not read the labelled record
/// does not get the other one replaced.
#[tokio::test]
async fn an_update_that_fits_two_records_on_file_keeps_the_label_whoever_approves_it() -> R {
    let mut found = Vec::new();
    for kind in KINDS {
        for who in ["sam", "alex"] {
            for labelled in [0, 1] {
                let (a, token) = household().await?;
                let ids = stored_twice(&a, token, kind).await?;
                for id in ids {
                    set(&a, kind, id, "status = 'current'").await?;
                }
                label(&a, kind, ids[labelled]).await?;
                let third = send(&a, token, ISSUER, "third", &[kind.resource(true)]).await?;
                let card = cards(&a, third).await?[0];
                done(&a, who, &format!("/review/{card}/accept"), json!({})).await?;
                let rows = current(&a, kind).await?;
                let new = rows.iter().find(|r| !ids.contains(&r.id)).expect("the approved record");
                let case = format!("{kind:?}, {who} approves, label on {labelled}");
                if rows.len() != 3 || new.supersedes.is_some() || new.sensitivity != [LABEL] {
                    found.push(format!("{case}: {rows:?}"));
                }
                for (reader, expected) in [("alex", true), ("sam", false)] {
                    let (_, list) = a.get(reader, kind.list()).await?;
                    if list.to_string().contains(&new.id.to_string()) != expected {
                        found.push(format!("{case}: {reader} reads the update: {}", !expected));
                    }
                }
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

/// A result was stored twice, and the older version is in a category that Sam may not read at all. When that one has a
/// label, the update is stored beside it with the label, also when the version that Sam may read is on file or was
/// withdrawn by a person. That version stays as it is, and the answer is the one of a new record. Without a label the
/// older version does not count, and the update replaces the other one.
#[tokio::test]
async fn an_update_keeps_the_label_of_a_version_in_a_category_that_the_reviewer_may_not_read() -> R {
    let kind = Kind::Result;
    let mut found = Vec::new();
    let (new, _) = {
        let (a, token) = household().await?;
        sam_approves(&a, token, kind.resource(true), Value::Null).await?
    };
    for labelled in [true, false] {
        for withdrawn in [false, true] {
            let case = format!("labelled {labelled}, the other one withdrawn {withdrawn}");
            let (a, token) = household().await?;
            let [vital, lab] = stored_twice(&a, token, kind).await?;
            set(&a, kind, vital, "status = 'current', category = 'vital-signs'").await?;
            set(&a, kind, lab, "status = 'current'").await?;
            if labelled {
                label(&a, kind, vital).await?;
            }
            if withdrawn {
                withdraw(&a, kind, lab).await?;
            }
            let mut expected = (row(&a, kind, vital).await?, row(&a, kind, lab).await?);
            let (answer, stored) = sam_approves(&a, token, kind.resource(true), Value::Null).await?;
            assert_eq!(stored.len(), 1, "{case}: {answer}");
            if answer != new {
                found.push(format!("{case}: the answer is {answer}, not {new}"));
            }
            let rows = current(&a, kind).await?;
            let update = rows.iter().find(|r| r.id == stored[0]).expect("the approved record");
            let follows = (!labelled).then_some(lab);
            let labels: &[&str] = if labelled { &[LABEL] } else { &[] };
            if update.supersedes != follows || update.sensitivity != labels {
                found.push(format!("{case}: {update:?}, and {lab} is the other one"));
            }
            if !labelled && !withdrawn {
                expected.1.1 = "superseded".into();
            }
            let after = (row(&a, kind, vital).await?, row(&a, kind, lab).await?);
            if after != expected {
                found.push(format!("{case}: {after:?}, not {expected:?}"));
            }
            for (who, reads) in [("alex", true), ("sam", !labelled)] {
                let (status, list) = a.get(who, kind.list()).await?;
                assert_eq!(status, StatusCode::OK, "{list}");
                if list.to_string().contains(&stored[0].to_string()) != reads {
                    found.push(format!("{case}: {who} reads the update: {}", !reads));
                }
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

/// Two issuers can use one id for different records, so a record known to come from another issuer gets no label.
#[tokio::test]
async fn a_record_of_another_issuer_gets_no_label() -> R {
    for kind in KINDS {
        let (a, token) = household().await?;
        let old = first_file(&a, token, &[kind]).await?.1[0];
        label(&a, kind, old).await?;
        let resource = kind.resource(true);
        let (answer, stored) = sam_approves_from(&a, token, "urn:synthetic-lab-b", resource, Value::Null).await?;
        assert_eq!(stored.len(), 1, "{kind:?}: {answer}");
        let rows = current(&a, kind).await?;
        assert_eq!(rows.len(), 2, "{kind:?}: {rows:?}");
        let new = rows.iter().find(|r| r.id == stored[0]).expect("the approved record");
        assert_eq!(new.supersedes, None, "{kind:?}");
        assert!(
            new.sensitivity.is_empty(),
            "{kind:?}: labels of another issuer: {new:?}"
        );
    }
    Ok(())
}

/// A relative can be closed without a label. The one that comes back is closed too.
#[tokio::test]
async fn a_restricted_relative_that_left_with_its_file_stays_restricted() -> R {
    let (a, token) = household().await?;
    let kind = Kind::Relative;
    let (document, stored) = first_file(&a, token, &[kind]).await?;
    set(&a, kind, stored[0], "restricted = true").await?;
    let body = json!({"reason": "synthetic wrong file"});
    done(&a, "alex", &format!("/documents/{document}/retract"), body).await?;
    let (_, back) = sam_approves(&a, token, kind.resource(true), Value::Null).await?;
    assert_eq!(back.len(), 1);
    assert_eq!(row(&a, kind, back[0]).await?.0["restricted"], json!(true));
    let (_, list) = a.get("sam", kind.list()).await?;
    assert!(!list.to_string().contains(kind.marker()), "{list}");
    Ok(())
}

#[tokio::test]
async fn the_answer_is_the_one_of_a_record_without_a_label() -> R {
    for kind in KINDS {
        let mut answers = Vec::new();
        for labelled in [true, false] {
            let (a, token) = household().await?;
            let old = first_file(&a, token, &[kind]).await?.1[0];
            if labelled {
                label(&a, kind, old).await?;
            }
            let (answer, stored) = sam_approves(&a, token, kind.resource(true), Value::Null).await?;
            assert_eq!(stored.len(), 1, "{kind:?}: {answer}");
            answers.push(answer);
        }
        assert_eq!(answers[0], answers[1], "{kind:?}: the answer tells of the label");
    }
    Ok(())
}

/// The file holds exactly the labelled record. An answer without a stored record would tell that it is on file, so the
/// copy is stored beside it, with its label. Sam does not see that one either, so a second copy adds one more.
#[tokio::test]
async fn a_copy_of_a_labelled_record_is_answered_like_a_new_record() -> R {
    for kind in KINDS {
        let (a, token) = household().await?;
        let old = first_file(&a, token, &[kind]).await?.1[0];
        label(&a, kind, old).await?;
        let before = row(&a, kind, old).await?;
        let (answer, _) = sam_approves(&a, token, kind.resource(false), Value::Null).await?;
        let again = a_second_copy(&a, token, kind).await?;
        let rows = current(&a, kind).await?;
        assert_eq!((rows.len(), again), (3, 1), "{kind:?}: {rows:?}");
        for one in &rows {
            assert_eq!(one.supersedes, None, "{kind:?}: {rows:?}");
            assert_eq!(one.sensitivity, [LABEL], "{kind:?}: {rows:?}");
        }
        assert_eq!(
            row(&a, kind, old).await?,
            before,
            "{kind:?}: the labelled record changed"
        );

        let (a, token) = household().await?;
        let (new, _) = sam_approves(&a, token, kind.resource(false), Value::Null).await?;
        assert_eq!(answer, new, "{kind:?}: the answer tells of the stored copy");
    }
    Ok(())
}

/// The stored record has no label, but the file it came from is closed to Sam. Its update replaces it and gets no label.
/// A copy of it is stored beside it. Sam sees that one, so a second copy stores nothing.
#[tokio::test]
async fn an_update_replaces_a_record_whose_file_is_closed() -> R {
    for kind in KINDS {
        for updated in [true, false] {
            let (a, token) = household().await?;
            let (document, stored) = first_file(&a, token, &[kind]).await?;
            sqlx::query("update document set flags = flags || '{\"sensitive\": 1}' where id = $1")
                .bind(document)
                .execute(&a.rt.pool)
                .await?;
            let (status, _) = a.get("sam", &format!("/documents/{document}/file")).await?;
            assert_eq!(status, StatusCode::FORBIDDEN, "the first file is open to Sam");
            let (answer, new) = sam_approves(&a, token, kind.resource(updated), Value::Null).await?;
            assert_eq!(new.len(), 1, "{kind:?}, updated {updated}: {answer}");
            if !updated {
                assert_eq!(a_second_copy(&a, token, kind).await?, 0, "{kind:?}: a second copy");
            }
            let rows = current(&a, kind).await?;
            let mut now: Vec<_> = rows.iter().map(|r| (r.id, r.supersedes)).collect();
            let mut expected = if updated {
                vec![(new[0], Some(stored[0]))]
            } else {
                vec![(new[0], None), (stored[0], None)]
            };
            now.sort();
            expected.sort();
            assert_eq!(now, expected, "{kind:?}, updated {updated}");
            assert!(rows.iter().all(|r| r.sensitivity.is_empty()), "{kind:?}: {rows:?}");
        }
    }
    Ok(())
}

/// A person changed the record, by hand or when they approved it, and it has a label. Then its source sends exactly what
/// it sent before, and Sam approves that. What the person changed stays as it is. The copy is stored beside it with the
/// label, and the answer is the one of a new record.
#[tokio::test]
async fn a_copy_of_what_the_source_sent_leaves_what_a_person_changed() -> R {
    let mut found = Vec::new();
    for kind in KINDS {
        let (a, token) = household().await?;
        let (new, sent) = sam_approves(&a, token, kind.resource(false), Value::Null).await?;
        let (sent, _) = row(&a, kind, sent[0]).await?;
        for by_hand in [true, false] {
            let (a, token) = household().await?;
            let changed = if by_hand {
                let old = first_file(&a, token, &[kind]).await?.1[0];
                correct(&a, kind, old).await?
            } else {
                let first = send(&a, token, ISSUER, "first", &[kind.resource(false)]).await?;
                let card = cards(&a, first).await?[0];
                let edits = match kind {
                    Kind::Result => json!({"printed_value": "5.8", "value_num": "5.8"}),
                    Kind::Condition => json!({"onset": "2015-02-01"}),
                    Kind::Relative => json!({"born_year": 1961}),
                    Kind::Dose => json!({"dose": 2, "note": "with food"}),
                };
                done(&a, "alex", &format!("/review/{card}/accept"), json!({"edits": edits})).await?;
                current(&a, kind).await?[0].id
            };
            label(&a, kind, changed).await?;
            let before = row(&a, kind, changed).await?;
            let field = match kind {
                Kind::Result => "printed_value",
                Kind::Condition => "onset",
                Kind::Relative => "born_year",
                Kind::Dose => "dose",
            };
            assert_ne!(
                before.0[field], sent[field],
                "{kind:?}, by hand {by_hand}: nothing changed"
            );
            let (answer, stored) = sam_approves(&a, token, kind.resource(false), Value::Null).await?;
            let after = row(&a, kind, changed).await?;
            let rows = current(&a, kind).await?;
            let copy = rows.iter().find(|r| stored == [r.id]);
            let beside = copy.is_some_and(|r| r.supersedes.is_none() && r.sensitivity == [LABEL]);
            if after != before || !beside || answer != new {
                found.push(format!("{kind:?}, by hand {by_hand}: {answer}, {after:?}, {rows:?}"));
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

/// Sam edits an update that names no amount. Whether the edit is accepted is the same as for a new dose: nothing of the
/// labelled entry that it replaces fills in for what the update leaves out.
#[tokio::test]
async fn an_edited_update_of_a_labelled_dose_is_judged_like_a_new_dose() -> R {
    let mut sent = Kind::Dose.resource(true);
    sent.as_object_mut().expect("a resource").shift_remove("dosage");
    // an amount needs a unit
    for (edits, accepted) in [
        (
            json!({"note": "synthetic note"}),
            Some((None, Value::Null, json!("synthetic note"))),
        ),
        (
            json!({"dose": 2, "unit": "drop"}),
            Some((Some(2.0), json!("drop"), Value::Null)),
        ),
        (json!({"dose": 2}), None),
    ] {
        let (a, token) = household().await?;
        let old = first_file(&a, token, &[Kind::Dose]).await?.1[0];
        label(&a, Kind::Dose, old).await?;
        let (before, _) = row(&a, Kind::Dose, old).await?;
        assert_eq!(before["unit"], "tablet", "{before}");
        let (answer, stored) = sam_approves(&a, token, sent.clone(), edits.clone()).await?;
        let (new, _) = {
            let (a, token) = household().await?;
            sam_approves(&a, token, sent.clone(), edits.clone()).await?
        };
        assert_eq!(answer, new, "{edits}: the answer tells of the labelled entry");
        assert_eq!(stored.len(), usize::from(accepted.is_some()), "{edits}: {answer}");
        let rows = current(&a, Kind::Dose).await?;
        let expected = stored.first().map_or((old, None), |new| (*new, Some(old)));
        assert_eq!(rows.len(), 1, "{edits}: {rows:?}");
        assert_eq!((rows[0].id, rows[0].supersedes), expected, "{edits}");
        assert_eq!(rows[0].sensitivity, [LABEL], "{edits}");
        if let Some(expected) = accepted {
            let (new, _) = row(&a, Kind::Dose, stored[0]).await?;
            let taken = (new["dose"].as_f64(), new["unit"].clone(), new["note"].clone());
            assert_eq!(taken, expected, "{edits}: {new}");
        }
        let (after, _) = row(&a, Kind::Dose, old).await?;
        assert_eq!(after, before, "{edits}: the labelled entry changed");
    }
    Ok(())
}

/// A newer version upgrades the database while this server runs: before the approval, or during it, right after its first
/// write. The server saves neither an update of a labelled record nor a new record, and both answers are the same.
#[tokio::test]
async fn a_server_older_than_its_database_refuses_an_update_and_a_new_record_alike() -> R {
    const NEWER: &str = "insert into schema_migrations (version, name, checksum) values (9999, 'future', 'synthetic')";
    let mut found = Vec::new();
    for kind in KINDS {
        for during in [false, true] {
            let mut answers = Vec::new();
            for on_file in [true, false] {
                let (a, token) = household().await?;
                let mut old = None;
                if on_file {
                    let id = first_file(&a, token, &[kind]).await?.1[0];
                    label(&a, kind, id).await?;
                    old = Some((id, row(&a, kind, id).await?));
                }
                let second = send(&a, token, ISSUER, "second", &[kind.resource(true)]).await?;
                let card = cards(&a, second).await?[0];
                // the upgrade before the approval also changed the table: it takes no row of this server
                let (when, step) = if during {
                    ("insert or update", format!("{NEWER} on conflict do nothing"))
                } else {
                    sqlx::query(NEWER).execute(&a.rt.pool).await?;
                    ("insert", "raise exception 'a synthetic column is missing'".to_owned())
                };
                let function = format!(
                    "create function synthetic_upgrade() returns trigger language plpgsql as \
                     $$ begin {step}; return null; end $$"
                );
                let trigger = format!(
                    "create trigger synthetic_upgrade after {when} on {} for each row \
                     execute function synthetic_upgrade()",
                    kind.table()
                );
                for sql in [function, trigger] {
                    sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&a.rt.pool).await?;
                }
                let (status, answer) = a
                    .post("sam", &format!("/review/{card}/accept"), Some(json!({})))
                    .await?;
                let rows = current(&a, kind).await?;
                let refused = status == StatusCode::SERVICE_UNAVAILABLE && answer.to_string().contains("schema_newer");
                let same = match &old {
                    Some((id, before)) => rows.len() == 1 && row(&a, kind, *id).await? == *before,
                    None => rows.is_empty(),
                };
                if !refused || !same {
                    found.push(format!(
                        "{kind:?}, on file {on_file}, during {during}: {status} {answer}, {rows:?}"
                    ));
                }
                answers.push((status, answer));
            }
            if answers[0] != answers[1] {
                found.push(format!("{kind:?}, during {during}: the answers differ: {answers:?}"));
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

/// A labelled record was withdrawn and came back with an update, which kept the label. Then a person corrected it by
/// hand. The next update has the label that the correction has: one that the person took off stays off. Only a corrected
/// dose is replaced. For the other kinds nothing is, and the label comes from the last version in the history.
#[tokio::test]
async fn an_update_after_a_correction_has_the_label_that_the_correction_has() -> R {
    let mut found = Vec::new();
    for kind in KINDS {
        for taken_off in [true, false] {
            let (a, token) = household().await?;
            let old = first_file(&a, token, &[kind]).await?.1[0];
            label(&a, kind, old).await?;
            withdraw(&a, kind, old).await?;
            let again = send(&a, token, ISSUER, "again", &[kind.resource(true)]).await?;
            let card = cards(&a, again).await?[0];
            done(&a, "alex", &format!("/review/{card}/accept"), json!({})).await?;
            let rows = current(&a, kind).await?;
            assert_eq!(rows.len(), 1, "{kind:?}: {rows:?}");
            assert_eq!(rows[0].sensitivity, [LABEL], "{kind:?}: it came back with the label");
            let corrected = correct(&a, kind, rows[0].id).await?;
            if taken_off {
                set(&a, kind, corrected, "sensitivity = '{}'").await?;
            } else {
                label(&a, kind, corrected).await?;
            }
            let (answer, stored) = sam_approves(&a, token, kind.resource(false), Value::Null).await?;
            assert_eq!(stored.len(), 1, "{kind:?}: {answer}");
            let rows = current(&a, kind).await?;
            let follows = (kind == Kind::Dose).then_some(corrected);
            let expected: &[&str] = if taken_off { &[] } else { &[LABEL] };
            let right = rows.len() == 1
                && (rows[0].id, rows[0].supersedes) == (stored[0], follows)
                && rows[0].sensitivity == expected;
            if !right {
                found.push(format!("{kind:?}, label taken off {taken_off}: {rows:?}"));
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}
