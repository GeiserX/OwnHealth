//! Lane C fixtures (`tests/imports/conftest.py`): a throwaway database with the Rivera family, a blob
//! store in a temp dir, and synthetic FHIR files and Apple Health exports stored as documents.
#![allow(dead_code)]

use std::path::PathBuf;

use ownhealth_auth::household::{Identity, set_identity};
use ownhealth_core::access::get_profile;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::fhir::versions::CORRECTED_BY_PERSON;
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::observations::{get_observation, retract_observation};
use ownhealth_core::testing::TestDb;
use ownhealth_ingest_structured::fhir::import_fhir;
use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

pub type R = anyhow::Result<()>;

pub const JSON: &str = "application/fhir+json";
pub const ZIP: &str = "application/zip";

pub struct Env {
    pub db: TestDb,
    pub dir: tempfile::TempDir,
    pub blobs: BlobStore,
}

impl Env {
    pub async fn new() -> anyhow::Result<Env> {
        ownhealth_ingest_structured::register();
        let db = TestDb::new().await?;
        let dir = tempfile::tempdir()?;
        let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
        Ok(Env { db, dir, blobs })
    }

    pub async fn tx(&self) -> anyhow::Result<Transaction<'static, Postgres>> {
        Ok(self.db.pool.begin().await?)
    }
}

pub async fn family(conn: &mut PgConnection) -> anyhow::Result<Family> {
    Ok(create_rivera_family(conn, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?)
}

/// `store_doc(conn, family, slug, data, filename, mime)` -> document id.
pub async fn store_doc(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    fam: &Family,
    slug: &str,
    data: &[u8],
    filename: &str,
    mime: &str,
) -> anyhow::Result<Uuid> {
    let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Profile(fam.profile(slug)), data)?;
    // An upload locks its profile, and a test then imports the file in the same transaction, where an
    // import of relatives takes the household's history head: take the head first, as the import's
    // own entry points do. In the app the upload commits before its import job starts.
    ownhealth_core::family::shared::lock_history(&mut *conn, fam.household_id).await?;
    let d = create_document(
        conn,
        &NewDocument {
            filename: Some(filename),
            ..NewDocument::upload(fam.household_id, Some(fam.profile(slug)), &sha, mime, data.len() as i64)
        },
    )
    .await?;
    Ok(d.id)
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures")
}

/// The bytes of `fixtures/fhir/<name>`.
pub fn fhir_file(name: &str) -> Vec<u8> {
    std::fs::read(fixtures().join("fhir").join(name)).unwrap_or_else(|e| panic!("fixture {name}: {e}"))
}

/// Correct the sex at birth and the birth date of `profile` as `PUT /api/profiles/{p}/identity` does:
/// under the profile's `FOR UPDATE` lock, with the re-derivation of the stored results queued.
pub async fn correct_identity(conn: &mut PgConnection, profile: Uuid, sex: &str, born: &str) -> R {
    let now = get_profile(&mut *conn, profile)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no profile {profile}"))?;
    let corrected = Identity {
        display_name: now.display_name,
        birth_date: Some(born.parse()?),
        sex_at_birth: Some(sex.into()),
        country: now.country,
    };
    set_identity(conn, profile, &corrected)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    Ok(())
}

pub async fn backend(conn: &mut PgConnection) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()").fetch_one(conn).await?)
}

/// Commit `holding` once backend `waiter` waits for a lock it holds. An error when that does not
/// happen within 30 s; `holding` commits then too, so the waiter ends.
pub async fn commit_once_waited_for(pool: &PgPool, mut holding: Transaction<'static, Postgres>, waiter: i32) -> R {
    let holder = backend(&mut holding).await?;
    let waited = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let waits: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where pid = $1 \
                 and wait_event_type = 'Lock' and $2 = any(pg_blocking_pids(pid)))",
            )
            .bind(waiter)
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waits {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    holding.commit().await?;
    waited.map_err(|_| anyhow::anyhow!("the import never waited for the correction"))?
}

/// A bundle for Alex Rivera, born `born`, with one glucose of 60 mg/dL and these ranges.
pub fn glucose_bundle(born: &str, ranges: &Value) -> Value {
    json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"fullUrl": "resource:0", "resource": {"resourceType": "Patient",
            "name": [{"family": "Rivera", "given": ["Alex"]}], "birthDate": born}},
        {"fullUrl": "resource:1", "resource": {"resourceType": "Observation", "status": "final",
            "category": [{"coding": [{
                "system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
            "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
            "subject": {"reference": "resource:0"}, "effectiveDateTime": "2026-05-12T09:00:00+02:00",
            "valueQuantity": mg_dl(60), "referenceRange": ranges}}
    ]})
}

fn mg_dl(value: i64) -> Value {
    json!({"value": value, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"})
}

/// Up to 80 mg/dL for men and up to 40 for women: 60 is normal for a man and high for a woman.
pub fn ranges_by_sex() -> Value {
    let range = |code: &str, high: i64| {
        json!({"high": mg_dl(high),
            "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": code}]}]})
    };
    json!([range("248153007", 80), range("248152002", 40)])
}

/// Up to 40 mg/dL for a child and up to 80 for an adult: 60 is high for a child and normal for an adult.
pub fn ranges_by_age() -> Value {
    let years = |n: i64| json!({"value": n, "unit": "years", "system": "http://unitsofmeasure.org", "code": "a"});
    json!([
        {"high": mg_dl(40), "age": {"low": years(0), "high": years(17)}},
        {"high": mg_dl(80), "age": {"low": years(18), "high": years(120)}},
    ])
}

/// The identity an import answered, then the flag and the upper limit of the result it stored (None
/// when it stored none).
pub type Judged = (String, Option<(Option<String>, Option<f64>)>);

pub fn judged(identity: &str, flag: &str, high: f64) -> Judged {
    (identity.into(), Some((Some(flag.into()), Some(high))))
}

/// The flag and the upper limit of the current result `document` brought.
pub async fn stored_result(pool: &PgPool, document: Uuid) -> anyhow::Result<Option<(Option<String>, Option<f64>)>> {
    Ok(sqlx::query_as(
        "select interpretation, ref_high::float8 from observation where document_id = $1 and status = 'current'",
    )
    .bind(document)
    .fetch_optional(pool)
    .await?)
}

/// One lab result of Alex's as its laboratory sends it.
pub fn lab_result(id: &str, loinc: &str, name: &str, value: f64, unit: &str) -> Value {
    json!({
        "resourceType": "Observation", "id": id, "status": "final",
        "category": [{"coding": [{
            "system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
        "code": {"coding": [{"system": "http://loinc.org", "code": loinc, "display": name}]},
        "subject": {"reference": "Patient/alex-rivera"}, "effectiveDateTime": "2026-05-12T09:00:00+02:00",
        "valueQuantity": {"value": value, "unit": unit, "system": "http://unitsofmeasure.org", "code": unit},
    })
}

/// Import `resources` as a new file of Alex's: the export `export` of one laboratory, which names its
/// patient the same way in every file. With `reviewed` every row waits for a person, as in a file an
/// assistant sent.
pub async fn import_labs(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    export: &str,
    resources: &[Value],
    reviewed: bool,
) -> anyhow::Result<(Uuid, ImportSummary)> {
    import_labs_born(conn, env, fam, export, "1979-05-14", resources, reviewed).await
}

/// Alex as the patient of a file: `lab` is the identifier system of its laboratory.
pub fn lab_patient(lab: &str, born: &str) -> Value {
    json!({
        "resourceType": "Patient", "id": "alex-rivera", "name": [{"family": "Rivera", "given": ["Alex"]}],
        "birthDate": born, "identifier": [{"system": lab, "value": "synthetic-alex"}],
    })
}

/// [`import_labs`] from a file that says Alex was born on `born`.
pub async fn import_labs_born(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    export: &str,
    born: &str,
    resources: &[Value],
    reviewed: bool,
) -> anyhow::Result<(Uuid, ImportSummary)> {
    let patient = lab_patient("urn:labnorte", born);
    import_labs_for(conn, env, fam, export, &patient, resources, reviewed).await
}

/// [`import_labs`] from a file whose first Patient is `patient`.
pub async fn import_labs_for(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    export: &str,
    patient: &Value,
    resources: &[Value],
    reviewed: bool,
) -> anyhow::Result<(Uuid, ImportSummary)> {
    let mut entries = vec![json!({"resource": patient})];
    entries.extend(resources.iter().map(|resource| json!({"resource": resource})));
    let bundle = json!({"resourceType": "Bundle", "id": export, "type": "collection", "entry": entries});
    let name = format!("{export}.json");
    let doc = store_doc(
        &mut *conn,
        &env.blobs,
        fam,
        "alex",
        &serde_json::to_vec(&bundle)?,
        &name,
        JSON,
    )
    .await?;
    if reviewed {
        ownhealth_core::documents::mark_reviewed_ingest(&mut *conn, doc).await?;
    }
    let summary = import_fhir(&mut *conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

/// Alex types `value` over the stored result `id`, keeping its time. The id of the new version.
pub async fn correct_lab(conn: &mut PgConnection, fam: &Family, id: Uuid, value: &str) -> anyhow::Result<Uuid> {
    let old = get_observation(&mut *conn, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no result {id}"))?;
    let typed = ManualObservation {
        profile_id: old.profile_id,
        user_id: fam.user("alex"),
        name: &old.printed_name,
        value,
        unit: old.printed_unit.as_deref(),
        effective_at: old.preserved_effective_at(),
        note: None,
        category: None,
        loinc: None,
        value_code: None,
        corrects: Some(id),
        reason: Some("synthetic typo"),
    };
    Ok(add_manual_observation(conn, &typed).await?.id)
}

/// Alex withdraws the stored result `id`, as the retract route does.
pub async fn withdraw_lab(conn: &mut PgConnection, id: Uuid) -> R {
    Ok(retract_observation(conn, id, "synthetic entry error").await?)
}

/// The results shown under `name`: their ids and printed values.
pub async fn live_labs(conn: &mut PgConnection, fam: &Family, name: &str) -> anyhow::Result<Vec<(Uuid, String)>> {
    Ok(sqlx::query_as(
        "select id, printed_value from observation where profile_id = $1 and printed_name = $2 \
         and status in ('current', 'provisional') order by recorded_at, id",
    )
    .bind(fam.profile("alex"))
    .bind(name)
    .fetch_all(conn)
    .await?)
}

/// The open results `doc` holds for review: the item, the printed name and the stored result each
/// would replace, by name.
pub async fn held_labs(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<(Uuid, String, Option<Uuid>)>> {
    Ok(sqlx::query_as(
        "select id, payload->'observation'->>'printed_name', (payload->>'supersedes')::uuid from review_item \
         where document_id = $1 and status = 'open' and kind = 'candidate_row' order by 2, 1",
    )
    .bind(doc)
    .fetch_all(conn)
    .await?)
}

/// The refusal of an approval that would replace a person's correction.
#[track_caller]
pub fn assert_correction_stands<T: std::fmt::Debug>(answer: &ownhealth_core::Result<T>) {
    let code = answer.as_ref().err().and_then(|e| e.coded_code());
    assert_eq!(code, Some(CORRECTED_BY_PERSON), "{answer:?}");
}

/// The status of a review item.
pub async fn item_status(conn: &mut PgConnection, item: Uuid) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar("select status from review_item where id = $1")
        .bind(item)
        .fetch_one(conn)
        .await?)
}
