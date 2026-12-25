//! Issue 644: an assistant's file holds an update of a record its reviewer may not read. The card cannot name that
//! record, so its approval stored the update beside it as a new record: without the label, and with two current
//! versions. Synthetic Rivera family only.
//!
//! `fault_*` shows the fault: each fails while it is there. `same_*` compares two profiles that differ only in the
//! hidden record. Nothing a reviewer without the right, or an agent, reads may tell them apart.

mod lane_i;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read};

use axum::body::Body;
use http::{Request, StatusCode, header};
use lane_i::{App, R, app};
use ownhealth_auth::tokens::{NewToken, TokenIn, create_token};
use ownhealth_core::documents::import_transfer::{BeginImport, ImportKind, TransferAccess, append, begin, queue};
use ownhealth_core::jobs::{JobContext, run_one};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt as _;
use uuid::Uuid;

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

    /// The resource as first sent, or as its source sends it later. Only one value differs.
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
            Kind::Relative => "1963",
            Kind::Dose => "capsule",
        }
    }
}

/// Why the reviewer may not read the stored record.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hidden {
    /// It carries a label, and its file is closed with it.
    Label,
    /// It carries none, but the file it came from is closed.
    File,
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
async fn agent(a: &App) -> anyhow::Result<NewToken> {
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
    .await?)
}

struct Sent {
    document: Uuid,
    upload: Uuid,
    /// The result of the import job.
    summary: Value,
}

/// The assistant sends `resources` in a file, Alex lets the file in, and the import runs.
async fn send(a: &App, token: Uuid, bundle: &str, resources: &[Value]) -> anyhow::Result<Sent> {
    let patient = json!({"resourceType": "Patient", "id": "alex-rivera", "birthDate": "1979-05-14",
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
    Ok(Sent {
        document: serde_json::from_value(summary["document_id"].clone())?,
        upload: queued.upload_id,
        summary,
    })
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

/// A current record: its id, the version it replaced and its labels.
type Stored = (Uuid, Option<Uuid>, Vec<String>);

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

/// Alex, who reads everything, approved a first file with `kinds`, whose records are then hidden from Sam. Returns
/// the stored records. With `keep` false the records are gone again: the same profile, only without them. `closed`
/// says whether the first file is closed to Sam then, as it is unless Sam reads sensitive records.
async fn hidden_records(
    a: &App,
    token: Uuid,
    kinds: &[Kind],
    hidden: Hidden,
    keep: bool,
    closed: bool,
) -> anyhow::Result<Vec<Uuid>> {
    let resources: Vec<Value> = kinds.iter().map(|k| k.resource(false)).collect();
    let first = send(a, token, "first", &resources).await?;
    for card in cards(a, first.document).await? {
        let (status, answer) = a
            .post("alex", &format!("/review/{card}/accept"), Some(json!({})))
            .await?;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }
    let mut stored = Vec::new();
    for kind in kinds {
        let rows = current(a, *kind).await?;
        assert_eq!(rows.len(), 1, "{kind:?}: {rows:?}");
        stored.push(rows[0].0);
    }
    let mut tx = a.rt.pool.begin().await?;
    // Set up the stored rows without the triggers that keep them unchanged.
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    for (kind, id) in kinds.iter().zip(&stored) {
        let sql = if keep {
            format!(
                "update {} set sensitivity = case when $2::bool then array['mental_health'] else '{{}}' end where id = $1",
                kind.table()
            )
        } else {
            format!("delete from {} where id = $1 and $2::bool is not null", kind.table())
        };
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(hidden == Hidden::Label)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("update document set flags = flags || '{\"sensitive\": 1}' where id = $1")
        .bind(first.document)
        .execute(&mut *tx)
        .await?;
    // The cards of the first file go in both profiles: they would name its records.
    sqlx::query("delete from review_item where document_id = $1")
        .bind(first.document)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let file = format!("/documents/{}/file", first.document);
    let expected = if closed { StatusCode::FORBIDDEN } else { StatusCode::OK };
    assert_eq!(a.get("sam", &file).await?.0, expected, "the first file for Sam");
    Ok(stored)
}

// ------------------------------------------------------------------ the fault ----

/// What is wrong with the records of `kind` once an update of `old` was decided on: nothing when the update
/// replaced it and kept its label, or when it was not stored.
async fn faults(a: &App, kind: Kind, hidden: Hidden, old: Uuid, may_be_open: bool) -> anyhow::Result<Vec<String>> {
    let mut found = Vec::new();
    let rows = current(a, kind).await?;
    if rows.len() != 1 {
        found.push(format!("{} current records, not one", rows.len()));
    }
    for (id, replaced, labels) in &rows {
        if *id == old {
            if rows.len() == 1 && !may_be_open {
                found.push("the update was not stored".into());
            }
            continue;
        }
        if *replaced != Some(old) {
            found.push("the update does not name the record it replaces".into());
        }
        // Issue 618 keeps the label of a result, in another change than this branch.
        if hidden == Hidden::Label && kind != Kind::Result && labels != &["mental_health"] {
            found.push(format!("the label of the record is lost: {labels:?}"));
        }
        if hidden == Hidden::Label && kind == Kind::Result && replaced.is_none() && labels.is_empty() {
            found.push("the label of the result is lost: []".into());
        }
    }
    if hidden == Hidden::Label && !(kind == Kind::Result && rows.iter().any(|r| r.1 == Some(old))) {
        let (status, list) = a.get("sam", kind.list()).await?;
        assert_eq!(status, StatusCode::OK, "{list}");
        if list.to_string().contains(kind.marker()) {
            found.push("a reader without read:sensitive now reads the updated record".into());
        }
    }
    Ok(found)
}

/// Sam may review but not read the stored record. Whatever Sam's approval of its update answers, the update never
/// lands beside the record, and Alex can still approve it.
async fn fault(kind: Kind, hidden: Hidden, bulk: bool) -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    grant_sam(&a, &REVIEWER).await?;
    let token = agent(&a).await?;
    let old = hidden_records(&a, token.id, &[kind], hidden, true, true).await?[0];
    let update = send(&a, token.id, "second", &[kind.resource(true)]).await?;
    let open = cards(&a, update.document).await?;
    let [card] = open.as_slice() else {
        panic!("one card expected: {open:?}");
    };
    let (status, answer) = if bulk {
        let body = json!({"document_id": update.document});
        a.post("sam", "/review/bulk-accept", Some(body)).await?
    } else {
        a.post("sam", &format!("/review/{card}/accept"), Some(json!({})))
            .await?
    };
    let found = faults(&a, kind, hidden, old, true).await?;
    assert!(
        found.is_empty(),
        "FAULT {kind:?}, hidden by its {hidden:?}, bulk {bulk}: Sam's approval answered {status} and: {}. {answer}",
        found.join("; ")
    );
    if cards(&a, update.document).await?.is_empty() {
        return Ok(());
    }
    let (status, answer) = a
        .post("alex", &format!("/review/{card}/accept"), Some(json!({})))
        .await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let found = faults(&a, kind, hidden, old, false).await?;
    assert!(
        found.is_empty(),
        "{kind:?}, {hidden:?}, approved by Alex: {}",
        found.join("; ")
    );
    Ok(())
}

macro_rules! faults {
    ($($name:ident: $kind:ident, $hidden:ident, $bulk:literal;)*) => {$(
        #[tokio::test]
        async fn $name() -> R {
            fault(Kind::$kind, Hidden::$hidden, $bulk).await
        }
    )*};
}

faults! {
    fault_labelled_result: Result, Label, false;
    fault_labelled_result_in_bulk: Result, Label, true;
    fault_labelled_condition: Condition, Label, false;
    fault_labelled_relative: Relative, Label, false;
    fault_labelled_dose: Dose, Label, false;
    fault_result_of_a_closed_file: Result, File, false;
    fault_condition_of_a_closed_file: Condition, File, false;
    fault_relative_of_a_closed_file: Relative, File, false;
    fault_dose_of_a_closed_file: Dose, File, false;
}

/// The control: the same update approved by Alex, who reads the stored record, replaces it.
#[tokio::test]
async fn control_who_reads_the_record_replaces_it() -> R {
    ownhealth_ingest_structured::register();
    for hidden in [Hidden::Label, Hidden::File] {
        let a = app().await?;
        grant_sam(&a, &REVIEWER).await?;
        let token = agent(&a).await?;
        let old = hidden_records(&a, token.id, &KINDS, hidden, true, true).await?;
        let resources = KINDS.map(|k| k.resource(true));
        let update = send(&a, token.id, "second", &resources).await?;
        for card in cards(&a, update.document).await? {
            let (status, answer) = a
                .post("alex", &format!("/review/{card}/accept"), Some(json!({})))
                .await?;
            assert_eq!(status, StatusCode::OK, "{answer}");
        }
        for (kind, old) in KINDS.into_iter().zip(old) {
            let found = faults(&a, kind, hidden, old, false).await?;
            assert!(found.is_empty(), "{kind:?}, {hidden:?}: {}", found.join("; "));
        }
    }
    Ok(())
}

/// A rejection writes no record, whoever rejects.
#[tokio::test]
async fn control_a_rejection_writes_no_record() -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    grant_sam(&a, &REVIEWER).await?;
    let token = agent(&a).await?;
    let old = hidden_records(&a, token.id, &KINDS, Hidden::Label, true, true).await?;
    let resources = KINDS.map(|k| k.resource(true));
    let update = send(&a, token.id, "second", &resources).await?;
    for card in cards(&a, update.document).await? {
        let body = Some(json!({"reason": "not mine"}));
        let (status, answer) = a.post("sam", &format!("/review/{card}/reject"), body).await?;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }
    for (kind, old) in KINDS.into_iter().zip(old) {
        let ids: Vec<Uuid> = current(&a, kind).await?.into_iter().map(|r| r.0).collect();
        assert_eq!(ids, [old], "{kind:?}");
    }
    Ok(())
}

// ------------------------------------------------- what tells two profiles apart ----

/// Ids and times differ from run to run; nothing else may.
fn plain(v: &Value) -> anyhow::Result<String> {
    let mut text = v.to_string();
    for (pattern, name) in [
        (
            r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}",
            "<uuid>",
        ),
        (r#"src_[^"\\/ ]*"#, "<src>"),
        (r"doc_(undated|[0-9-]{10})_[0-9a-f]{8}", "<doc>"),
        // the hash of a state holds the ids of its sources
        (r"sha256:[0-9a-f]{64}", "<hash>"),
        (
            r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?(Z|[+-][0-9]{2}:[0-9]{2})",
            "<instant>",
        ),
    ] {
        text = regex::Regex::new(pattern)?.replace_all(&text, name).into_owned();
    }
    Ok(text)
}

/// The rows of `key` in a fixed order: rows of one transaction are listed by id, which differs from run to run.
fn sorted(mut v: Value, key: &str) -> anyhow::Result<Value> {
    if let Some(rows) = v.get_mut(key).and_then(Value::as_array_mut) {
        let mut keyed = Vec::new();
        for row in rows.drain(..) {
            keyed.push((plain(&row)?, row));
        }
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        rows.extend(keyed.into_iter().map(|(_, row)| row));
    }
    Ok(v)
}

type Seen = Vec<(String, String)>;

async fn see(a: &App, seen: &mut Seen, when: &str, uri: &str, key: &str) -> R {
    let (status, mut v) = a.get("sam", uri).await?;
    // each test household has a name of its own
    if let Some(name) = v.pointer_mut("/household/name") {
        *name = json!("household");
    }
    let v = sorted(v, key)?;
    let place = plain(&json!(uri))?;
    seen.push((format!("{when}: GET {place}"), format!("{status} {}", plain(&v)?)));
    Ok(())
}

/// What Sam reads about the cards of `document`.
async fn see_review(a: &App, seen: &mut Seen, when: &str, document: Uuid, cards: &[Uuid]) -> R {
    for uri in [
        "/review?profile=alex".to_string(),
        "/review?profile=alex&status=".to_string(),
        "/review?profile=alex&status=accepted".to_string(),
        "/review?profile=alex&status=rejected".to_string(),
        format!("/review?profile=alex&document_id={document}"),
    ] {
        see(a, seen, when, &uri, "items").await?;
    }
    for card in cards {
        see(a, seen, when, &format!("/review/{card}"), "").await?;
    }
    see(a, seen, when, "/me", "").await?;
    see(a, seen, when, &format!("/documents/{document}"), "").await?;
    see(a, seen, when, "/profiles/alex/documents", "items").await?;
    see(a, seen, when, "/jobs", "").await
}

/// The tool `name` as the agent's app calls it.
async fn tool(a: &App, token: &NewToken, name: &str, arguments: Value) -> anyhow::Result<Value> {
    let call = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments, "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}}},
    });
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {}", token.plaintext))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", name)
        .body(Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let v: Value = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(
        v.get("error").is_none() && v["result"]["isError"] != true,
        "{name}: {v}"
    );
    Ok(v["result"]["structuredContent"].clone())
}

/// What the agent that sent the file reads about it.
async fn see_agent(a: &App, seen: &mut Seen, when: &str, token: &NewToken, sent: &Sent) -> R {
    let pending = tool(a, token, "list_pending_documents", json!({"profile": "alex"})).await?;
    seen.push((format!("{when}: agent list_pending_documents"), plain(&pending)?));
    let transfer = json!({"profile": "alex", "transfer_id": sent.upload});
    let state = tool(a, token, "get_import_status", transfer).await?;
    seen.push((format!("{when}: agent get_import_status"), plain(&state)?));
    let health = tool(a, token, "get_health_status", json!({"profile": "alex"})).await?;
    assert!(health["data"]["review_open"].is_number(), "{health}");
    let open = health["data"]["review_open"].to_string();
    seen.push((format!("{when}: agent get_health_status review_open"), open));
    Ok(())
}

/// The lines of a full export for somebody with Sam's rights who manages the profile.
async fn see_export(a: &App, seen: &mut Seen, when: &str) -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_ops::export::{ExportReach, export_profile_for};
    let mut c = a.conn().await?;
    let sam = Principal::session(a.family.user("sam"), a.family.household_id);
    let alex = a.family.profile("alex");
    let reach = ExportReach::of(&effective_permission(&mut c, &sam, alex).await?);
    let mut archive = Cursor::new(Vec::new());
    let manifest = export_profile_for(&mut c, &a.rt.blobs, alex, &mut archive, "zip", reach).await?;
    seen.push((format!("{when}: export counts"), plain(&manifest["counts"])?));
    let mut zip = zip::ZipArchive::new(Cursor::new(archive.into_inner()))?;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        let name = plain(&json!(file.name()?.to_string()))?;
        // The log has its own place below; its rows carry hashes over ids.
        if !name.contains(".ndjson") || name.contains("audit") || name.contains("state_snapshot") {
            continue;
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let mut lines = Vec::new();
        for line in text.lines() {
            lines.push(plain(&serde_json::from_str(line)?)?);
        }
        lines.sort();
        seen.push((format!("{when}: export {name}"), lines.join("\n")));
    }
    Ok(())
}

/// The access log Sam may read, in its order, without row numbers and sizes: a size follows the length of the times
/// in the answer.
async fn see_log(a: &App, seen: &mut Seen, when: &str) -> R {
    let (status, mut log) = a.get("sam", "/audit?limit=500").await?;
    assert_eq!(status, StatusCode::OK, "{log}");
    log["next_before"] = Value::Null;
    for row in log["items"].as_array_mut().into_iter().flatten() {
        row["id"] = Value::Null;
        row["bytes_out"] = Value::Null;
    }
    seen.push((format!("{when}: access log"), plain(&log)?));
    Ok(())
}

/// One profile: the first file, its records hidden from Sam (`keep`) or gone, then the update, and all that Sam and
/// the agent read before, during and after Sam's decisions.
async fn walk(hidden: Hidden, keep: bool, sam: &[&str]) -> anyhow::Result<Seen> {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    grant_sam(&a, sam).await?;
    let token = agent(&a).await?;
    let closed = !sam.contains(&"read:sensitive");
    hidden_records(&a, token.id, &KINDS, hidden, keep, closed).await?;
    let resources = KINDS.map(|k| k.resource(true));
    let sent = send(&a, token.id, "second", &resources).await?;
    // cards of one import share their time: give each its own, in the order of the file
    sqlx::query(
        "update review_item set created_at = created_at \
         + make_interval(secs => split_part(payload->>'json_pointer', '/', 3)::int) where document_id = $1",
    )
    .bind(sent.document)
    .execute(&a.rt.pool)
    .await?;
    let cards = cards(&a, sent.document).await?;
    assert_eq!(cards.len(), KINDS.len());
    let mut seen = vec![("import result".to_string(), plain(&sent.summary)?)];

    see_review(&a, &mut seen, "before", sent.document, &cards).await?;
    see_agent(&a, &mut seen, "before", &token, &sent).await?;
    see_export(&a, &mut seen, "before").await?;

    let document = json!({"document_id": sent.document});
    let mut decide = async |what: &str, uri: String, body: Value| {
        let (status, answer) = a.post("sam", &uri, Some(body)).await?;
        seen.push((format!("answer: {what}"), format!("{status} {}", plain(&answer)?)));
        anyhow::Ok(())
    };
    for (card, kind) in cards.iter().zip(KINDS) {
        let uri = |action: &str| format!("/review/{card}/{action}");
        decide(&format!("reject {kind:?} without a reason"), uri("reject"), json!({})).await?;
        decide(
            &format!("reject {kind:?}"),
            uri("reject"),
            json!({"reason": "not mine"}),
        )
        .await?;
        decide(&format!("approve rejected {kind:?}"), uri("accept"), json!({})).await?;
        decide(&format!("reopen {kind:?}"), uri("reopen"), json!({})).await?;
        let edits = json!({"edits": {"src": {}}});
        decide(&format!("approve {kind:?} with a refused edit"), uri("accept"), edits).await?;
    }
    decide("bulk", "/review/bulk-accept".into(), document.clone()).await?;
    decide("bulk again", "/review/bulk-accept".into(), document).await?;
    for (card, kind) in cards.iter().zip(KINDS) {
        let uri = format!("/review/{card}/accept");
        decide(&format!("approve {kind:?}"), uri.clone(), json!({})).await?;
        decide(&format!("approve {kind:?} again"), uri, json!({})).await?;
    }

    see_review(&a, &mut seen, "after", sent.document, &cards).await?;
    see_agent(&a, &mut seen, "after", &token, &sent).await?;
    see_export(&a, &mut seen, "after").await?;
    see_log(&a, &mut seen, "after").await?;
    // Health pages beside the review: the lists, the status page and the summary somebody can take along.
    if hidden == Hidden::Label {
        for kind in KINDS {
            see(&a, &mut seen, "page", kind.list(), "items").await?;
        }
    }
    see(&a, &mut seen, "page", "/profiles/alex/status", "").await?;
    see(&a, &mut seen, "page", "/profiles/alex/dashboard", "").await?;
    let (status, ips) = a
        .post(
            "sam",
            "/profiles/alex/export",
            Some(json!({"fmt": "ips", "lang": "en"})),
        )
        .await?;
    seen.push(("page: summary export".into(), format!("{status} {}", plain(&ips)?)));
    see_log(&a, &mut seen, "page").await?;
    Ok(seen)
}

/// What was read at each place. The cards share one place once their ids are gone, so a place counts its reads.
fn places(seen: &Seen) -> BTreeMap<(&str, usize), &str> {
    let mut reads: BTreeMap<&str, usize> = BTreeMap::new();
    seen.iter()
        .map(|(place, text)| {
            let read = reads.entry(place.as_str()).or_default();
            *read += 1;
            ((place.as_str(), *read), text.as_str())
        })
        .collect()
}

/// The places where the two walks differ, with the first words that do. A place only one of them has differs too.
fn differences(with: &Seen, without: &Seen) -> Vec<String> {
    let (with, without) = (places(with), places(without));
    let all: BTreeSet<&(&str, usize)> = with.keys().chain(without.keys()).collect();
    all.into_iter()
        .filter_map(|key| {
            let text = |seen: &BTreeMap<(&str, usize), &str>| -> Vec<char> {
                seen.get(key).copied().unwrap_or("<absent>").chars().collect()
            };
            let (a, b) = (text(&with), text(&without));
            if a == b {
                return None;
            }
            let at = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
            let part = |s: &[char]| s.iter().skip(at.saturating_sub(80)).take(240).collect::<String>();
            let (place, read) = key;
            Some(format!(
                "{place} ({read})\n    with:    {}\n    without: {}",
                part(&a),
                part(&b)
            ))
        })
        .collect()
}

/// The differences in the review itself, and those on the pages beside it.
async fn compare(hidden: Hidden, sam: &[&str]) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let (with, without) = tokio::try_join!(walk(hidden, true, sam), walk(hidden, false, sam))?;
    Ok(differences(&with, &without)
        .into_iter()
        .partition(|difference| !difference.starts_with("page")))
}

/// Cards, lists, counts, answers, export, log and the agent's answers are the same with and without the hidden record.
#[tokio::test]
async fn same_review_with_and_without_a_labelled_record() -> R {
    let (review, _) = compare(Hidden::Label, &REVIEWER).await?;
    assert!(review.is_empty(), "FINDINGS {}:\n{}", review.len(), review.join("\n"));
    Ok(())
}

#[tokio::test]
async fn same_review_with_and_without_a_record_of_a_closed_file() -> R {
    // The record itself is open to Sam here, so the export holds it: that is no finding.
    let (review, _) = compare(Hidden::File, &REVIEWER).await?;
    let of_export = |d: &String| d.lines().next().is_some_and(|place| place.contains(": export "));
    let review: Vec<String> = review.into_iter().filter(|d| !of_export(d)).collect();
    assert!(review.is_empty(), "FINDINGS {}:\n{}", review.len(), review.join("\n"));
    Ok(())
}

/// The pages beside the review, for the same reader.
#[tokio::test]
async fn same_pages_with_and_without_a_labelled_record() -> R {
    let (_, pages) = compare(Hidden::Label, &REVIEWER).await?;
    assert!(pages.is_empty(), "FINDINGS {}:\n{}", pages.len(), pages.join("\n"));
    Ok(())
}

/// The comparison can tell the two profiles apart: for a reader who may read the record, it does.
#[tokio::test]
async fn control_the_comparison_finds_a_record_its_reader_may_read() -> R {
    let (review, pages) = compare(
        Hidden::Label,
        &["read:summary", "read:labs", "read:records", "read:sensitive"],
    )
    .await?;
    assert!(
        review.iter().any(|d| d.starts_with("after: export ")),
        "the export is the same: {}",
        review.join("\n")
    );
    assert!(!pages.is_empty(), "no page shows the record to its reader");
    Ok(())
}
