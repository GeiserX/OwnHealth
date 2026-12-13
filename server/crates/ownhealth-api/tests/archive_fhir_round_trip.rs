//! A profile's export moved into a fresh profile, through the real zip and the real FHIR import: the
//! local privacy labels, a medicine's typed fields and every version's lifecycle come back as they
//! left, and nothing withdrawn becomes a fact or a proposal again. Synthetic records only.

use std::io::{Cursor, Read};

use ownhealth_core::access::{ProfileIn, create_household, create_profile, get_profile};
use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record, list_records, retract_record, supersede_record};
use ownhealth_core::testing::TestDb;
use ownhealth_ingest_structured::fhir::{import_resources, read_entries};
use ownhealth_ops::export::export_profile;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

type R = anyhow::Result<()>;

struct Env {
    db: TestDb,
    _dir: tempfile::TempDir,
    blobs: BlobStore,
}

async fn env() -> anyhow::Result<Env> {
    ownhealth_ops::register();
    ownhealth_ingest_structured::register();
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let settings = db.settings(dir.path())?;
    let blobs = BlobStore::for_settings(&settings)?;
    Ok(Env { db, _dir: dir, blobs })
}

async fn new_profile(c: &mut PgConnection, household: &str) -> anyhow::Result<Uuid> {
    let h = create_household(&mut *c, household).await?;
    Ok(create_profile(
        &mut *c,
        &ProfileIn {
            household_id: h,
            slug: "dana".into(),
            display_name: "Dana Synthetic".into(),
            relationship: Some("self".into()),
            birth_date: chrono::NaiveDate::from_ymd_opt(1980, 2, 3),
            sex_at_birth: Some("female".into()),
            country: Some("ES".into()),
            user_id: None,
            unit_pref: None,
        },
    )
    .await?)
}

fn src(profile: Uuid) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(profile),
        label: Some("manual".into()),
        ..SrcIn::manual(None)
    })
}

async fn add(c: &mut PgConnection, profile: Uuid, kind: &str, body: Value) -> anyhow::Result<Uuid> {
    add_with(c, profile, kind, body, "current").await
}

async fn add_with(
    c: &mut PgConnection,
    profile: Uuid,
    kind: &str,
    mut body: Value,
    status: &str,
) -> anyhow::Result<Uuid> {
    body["profile_id"] = json!(profile.to_string());
    let record = RecordIn::from_json(kind, body)?;
    let opts = RecordOptions {
        status,
        ..RecordOptions::new("person")
    };
    Ok(add_record(c, &record, &src(profile), opts).await?.id)
}

async fn correct(c: &mut PgConnection, profile: Uuid, kind: &str, old: Uuid, mut body: Value) -> anyhow::Result<Uuid> {
    body["profile_id"] = json!(profile.to_string());
    let record = RecordIn::from_json(kind, body)?;
    Ok(supersede_record(c, old, &record, &src(profile), "person", "corrected")
        .await?
        .id)
}

/// Every FHIR line of the profile's real export: the Patient first, then each clinical resource.
async fn export_fhir(env: &Env, profile: Uuid) -> anyhow::Result<Vec<Value>> {
    let mut tx = env.db.pool.begin().await?;
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let mut bytes = Cursor::new(Vec::new());
    export_profile(&mut tx, &env.blobs, profile, &mut bytes, "zip").await?;
    tx.commit().await?;
    let mut z = zip::ZipArchive::new(Cursor::new(bytes.into_inner()))?;
    let names: Vec<String> = z
        .file_names()
        .map(|n| n.map(|n| n.into_owned()))
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    let mut files: Vec<&String> = names
        .iter()
        .filter(|n| n.starts_with("fhir/") && n.ends_with(".ndjson"))
        .filter(|n| !["fhir/Provenance.ndjson", "fhir/DocumentReference.ndjson"].contains(&n.as_str()))
        .collect();
    files.sort_by_key(|n| *n != "fhir/Patient.ndjson");
    for name in files {
        let mut raw = Vec::new();
        z.by_name(name)?.read_to_end(&mut raw)?;
        for line in raw.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            out.push(serde_json::from_slice(line)?);
        }
    }
    Ok(out)
}

/// Import `lines` as one ndjson file into a fresh profile of a new household.
async fn import_fresh(env: &Env, household: &str, lines: &[Value]) -> anyhow::Result<(Uuid, ImportSummary)> {
    let mut c = env.db.pool.acquire().await?;
    let fresh = new_profile(&mut c, household).await?;
    let ndjson: Vec<u8> = lines.iter().map(|l| format!("{l}\n")).collect::<String>().into_bytes();
    let sha = env.blobs.put_bytes(BlobOwner::Profile(fresh), &ndjson)?;
    let household_id: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(fresh)
        .fetch_one(&mut *c)
        .await?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("archive.ndjson"),
            ..NewDocument::upload(
                household_id,
                Some(fresh),
                &sha,
                "application/fhir+ndjson",
                ndjson.len() as i64,
            )
        },
    )
    .await?;
    let (_, entries) = read_entries(&ndjson, true)?;
    let profile = get_profile(&mut c, fresh).await?.expect("fresh profile");
    // the import takes its profile's lock of the review order, so it runs in a transaction of its own, as
    // the import job runs it
    let mut tx = c.begin().await?;
    let (summary, identity) = import_resources(&mut tx, &entries, &profile, doc.id, "restore", None, "FHIR").await?;
    tx.commit().await?;
    assert_eq!(identity, "matched");
    Ok((fresh, summary))
}

/// The patient line first, then the rest in the given order.
fn reordered(lines: &[Value], reverse: bool) -> Vec<Value> {
    let (patient, mut rest): (Vec<Value>, Vec<Value>) =
        lines.iter().cloned().partition(|l| l["resourceType"] == "Patient");
    if reverse {
        rest.reverse();
    }
    patient.into_iter().chain(rest).collect()
}

async fn texts(c: &mut PgConnection, sql: &str, profile: Uuid) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(profile)
        .fetch_all(&mut *c)
        .await?;
    out.sort();
    Ok(out)
}

async fn proposals(c: &mut PgConnection, profile: Uuid) -> anyhow::Result<Vec<String>> {
    texts(
        c,
        "select coalesce(payload->'record'->>'text', payload->'record'->>'substance', \
         payload->'record'->>'vaccine', payload->>'note', '') from review_item where profile_id = $1",
        profile,
    )
    .await
}

#[tokio::test]
async fn local_privacy_labels_come_back_after_an_archive_transfer() -> R {
    let env = env().await?;
    let mut c = env.db.pool.acquire().await?;
    let from = new_profile(&mut c, "Synthetic origin").await?;
    let coded = |text: &str, code: &str, sensitivity: Value| {
        json!({"text": text, "code_system": "snomed", "code": code, "sensitivity": sensitivity,
               "verification_status": "confirmed"})
    };
    add(
        &mut c,
        from,
        "condition",
        coded("Low mood", "900000001", json!(["mental_health"])),
    )
    .await?;
    add(
        &mut c,
        from,
        "condition",
        coded("Clinic follow-up", "900000002", json!(["reproductive"])),
    )
    .await?;
    add(
        &mut c,
        from,
        "condition",
        coded("Combined note", "900000003", json!(["mental_health", "sexual_health"])),
    )
    .await?;
    add(
        &mut c,
        from,
        "condition",
        coded("Sprained ankle", "900000004", json!([])),
    )
    .await?;
    let lines = export_fhir(&env, from).await?;
    for (i, reverse) in [false, true].into_iter().enumerate() {
        let (to, summary) = import_fresh(&env, &format!("Synthetic copy {i}"), &reordered(&lines, reverse)).await?;
        assert_eq!(summary.accepted, 4, "{summary:?}");
        let labelled = texts(
            &mut c,
            "select text || ' ' || array_to_string(sensitivity, ',') from condition \
             where profile_id = $1 and status = 'current'",
            to,
        )
        .await?;
        assert_eq!(
            labelled,
            [
                "Clinic follow-up reproductive",
                "Combined note mental_health,sexual_health",
                "Low mood mental_health",
                "Sprained ankle ",
            ]
        );
        // an ordinary reader sees the same single condition in both profiles
        let ordinary = |rows: Vec<serde_json::Map<String, Value>>| {
            rows.iter()
                .map(|r| r["text"].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
        };
        let before = ordinary(list_records(&mut c, "condition", from, None, false).await?);
        let after = ordinary(list_records(&mut c, "condition", to, None, false).await?);
        assert_eq!((before.clone(), after), (vec!["Sprained ankle".to_string()], before));
    }
    Ok(())
}

#[tokio::test]
async fn a_medicine_keeps_its_typed_fields_after_an_archive_transfer() -> R {
    let env = env().await?;
    let mut c = env.db.pool.acquire().await?;
    let from = new_profile(&mut c, "Synthetic origin").await?;
    add(
        &mut c,
        from,
        "medication",
        json!({"kind": "supplement", "name": "Blend 7 Plus", "strength": "10 mg", "ingredient": "magnesium",
               "code_system": "rxnorm", "code": "990001"}),
    )
    .await?;
    add(
        &mut c,
        from,
        "medication",
        json!({"kind": "medication", "name": "Zetamag", "strength": "250 mg", "ingredient": "magnesium",
               "code_system": "rxnorm", "code": "990002"}),
    )
    .await?;
    let lines = export_fhir(&env, from).await?;
    // external readers still see the name with its strength
    let displays: Vec<&str> = lines
        .iter()
        .filter(|l| l["resourceType"] == "MedicationStatement")
        .filter_map(|l| l["medicationCodeableConcept"]["text"].as_str())
        .collect();
    assert_eq!(displays.len(), 2);
    assert!(displays.contains(&"Blend 7 Plus 10 mg"), "{displays:?}");
    let (to, summary) = import_fresh(&env, "Synthetic copy", &lines).await?;
    assert_eq!(summary.accepted, 2, "{summary:?}");
    let sql = "select kind || '|' || name || '|' || coalesce(strength, '') || '|' || coalesce(ingredient, '') \
               from medication_statement where profile_id = $1 and status = 'current'";
    assert_eq!(texts(&mut c, sql, to).await?, texts(&mut c, sql, from).await?);
    assert_eq!(
        texts(&mut c, sql, to).await?,
        [
            "medication|Zetamag|250 mg|magnesium",
            "supplement|Blend 7 Plus|10 mg|magnesium"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn withdrawn_versions_stay_out_after_an_archive_transfer() -> R {
    let env = env().await?;
    let mut c = env.db.pool.acquire().await?;
    let from = new_profile(&mut c, "Synthetic origin").await?;
    // one retracted-only record and one corrected pair of each kind
    let kinds: [(&str, Value, Value); 4] = [
        (
            "condition",
            json!({"text": "Wrong rash", "code_system": "snomed", "code": "900000011"}),
            json!({"text": "Old asthma", "code_system": "snomed", "code": "900000012"}),
        ),
        (
            "allergy",
            json!({"substance": "Synthetic nut", "code_system": "snomed", "code": "900000021"}),
            json!({"substance": "Synthetic pollen", "code_system": "snomed", "code": "900000022",
                   "criticality": "high"}),
        ),
        (
            "immunization",
            json!({"vaccine": "Mistaken shot", "code_system": "cvx", "code": "991", "occurred": "2020-01-02"}),
            json!({"vaccine": "Booster shot", "code_system": "cvx", "code": "992", "occurred": "2021-03-04"}),
        ),
        (
            "procedure",
            json!({"text": "Never done", "code_system": "snomed", "code": "900000031", "performed": "2019-05-06"}),
            json!({"text": "Knee scope", "code_system": "snomed", "code": "900000032", "performed": "2018-07-08"}),
        ),
    ];
    for (kind, withdrawn, kept) in &kinds {
        let gone = add(&mut c, from, kind, withdrawn.clone()).await?;
        retract_record(&mut c, kind, gone, "entered in error").await?;
        let old = add(&mut c, from, kind, kept.clone()).await?;
        let mut fixed = kept.clone();
        for key in ["text", "substance", "vaccine"] {
            if let Some(Value::String(s)) = fixed.get_mut(key) {
                s.push_str(" (corrected)");
            }
        }
        correct(&mut c, from, kind, old, fixed).await?;
    }
    // a value withdrawn as a typo
    let o = ObservationIn::from_json(json!({
        "profile_id": from, "printed_name": "Glucose", "printed_value": "999", "printed_unit": "mg/dL",
        "value_num": "999", "loinc": "2345-7", "alias_group": "glucose", "unit_ucum": "mg/dL",
        "value_canonical": "999", "unit_canonical": "mg/dL", "derivation_version": "test",
        "effective_at": "2026-01-10T08:00:00+00:00",
    }))?;
    let typo = commit_observation(&mut c, &o, &src(from), CommitOptions::new("person")).await?;
    ownhealth_core::lifecycle::retract(&mut c, "observation", typo.id, "typo").await?;
    // a version still waiting for review where it was exported
    add_with(
        &mut c,
        from,
        "condition",
        json!({"text": "Pending finding", "code_system": "snomed", "code": "900000041"}),
        "provisional",
    )
    .await?;

    let lines = export_fhir(&env, from).await?;
    for (i, reverse) in [false, true].into_iter().enumerate() {
        let (to, _) = import_fresh(&env, &format!("Synthetic copy {i}"), &reordered(&lines, reverse)).await?;
        let current = texts(
            &mut c,
            "select text from condition where profile_id = $1 and status = 'current' \
             union all select substance from allergy where profile_id = $1 and status = 'current' \
             union all select vaccine from immunization where profile_id = $1 and status = 'current' \
             union all select text from procedure where profile_id = $1 and status = 'current' \
             union all select printed_name from observation where profile_id = $1 and status <> 'retracted'",
            to,
        )
        .await?;
        assert_eq!(
            current,
            [
                "Booster shot (corrected)",
                "Knee scope (corrected)",
                "Old asthma (corrected)",
                "Synthetic pollen (corrected)",
            ],
            "order {i}"
        );
        // nothing withdrawn waits as an ordinary proposal; the unconfirmed version waits as itself
        let waiting = proposals(&mut c, to).await?;
        for gone in [
            "Wrong rash",
            "Synthetic nut",
            "Mistaken shot",
            "Never done",
            "Old asthma",
            "Synthetic pollen",
            "Booster shot",
            "Knee scope",
        ] {
            assert!(!waiting.iter().any(|w| w == gone), "{gone} proposed again: {waiting:?}");
        }
        let held: i64 = sqlx::query_scalar(
            "select count(*) from review_item where profile_id = $1 and kind = 'fhir_unmapped' \
             and payload::text like '%Pending finding%'",
        )
        .bind(to)
        .fetch_one(&mut *c)
        .await?;
        assert_eq!(held, 1, "order {i}: {waiting:?}");
    }
    Ok(())
}

#[tokio::test]
async fn archive_keeps_reaction_order_and_source_on_the_summary() -> R {
    let env = env().await?;
    let mut c = env.db.pool.acquire().await?;
    let from = new_profile(&mut c, "Synthetic origin").await?;
    let reactions = json!([
        {"manifestation":[{"text":"Itching"}],"severity":"mild"},
        {"description":"Tightness","manifestation":[{"text":"Wheezing"}],"severity":"severe"}
    ]);
    let id = add(
        &mut c,
        from,
        "allergy",
        json!({
            "substance":"Synthetic pollen",
            "fhir":{"resourceType":"AllergyIntolerance",
                "code":{"text":"Synthetic pollen","coding":[{"system":"http://snomed.info/sct","code":"900000051"}]},
                "reaction":reactions}
        }),
    )
    .await?;
    let lines = export_fhir(&env, from).await?;
    let (to, summary) = import_fresh(&env, "Synthetic copy", &lines).await?;
    assert_eq!(summary.accepted, 1, "{summary:?}");
    let (received, reference, doc): (Value, String, Uuid) = sqlx::query_as(
        "select a.fhir, s.import_ref, s.document_id from allergy a join src s on s.id = a.src_id where a.profile_id = $1"
    ).bind(to).fetch_one(&mut *c).await?;
    assert_eq!(received["reaction"], reactions);
    assert_eq!(reference, format!("restore/AllergyIntolerance/{id}"));
    assert_eq!(doc.to_string(), summary.document_id);
    let opts = ownhealth_rules::summary::Options {
        lang: "en".into(),
        specialty: "gp".into(),
        sensitive_open: false,
        as_of: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).expect("valid date"),
    };
    let sheet = ownhealth_rules::summary::build(&mut c, to, &["read:records".into()].into(), &opts).await?;
    assert_eq!(
        sheet["allergies"][0]["reaction"],
        "Itching (mild); Wheezing, Tightness (severe)"
    );
    Ok(())
}

#[tokio::test]
async fn archive_omits_an_invalid_stored_dose_without_rewriting_the_source() -> R {
    let env = env().await?;
    let mut c = env.db.pool.acquire().await?;
    let from = new_profile(&mut c, "Synthetic origin").await?;
    let id = add(
        &mut c,
        from,
        "immunization",
        json!({
            "vaccine":"Synthetic shot",
            "fhir":{"resourceType":"Immunization","vaccineCode":{"text":"Synthetic shot"},
                "protocolApplied":[{"doseNumberPositiveInt":-1},{"doseNumberPositiveInt":2}]}
        }),
    )
    .await?;
    let lines = export_fhir(&env, from).await?;
    let shot = lines
        .iter()
        .find(|r| r["resourceType"] == "Immunization")
        .expect("shot");
    assert_eq!(shot["protocolApplied"], json!([{"doseNumberPositiveInt":2}]));
    let source: Value = sqlx::query_scalar("select fhir from immunization where id = $1")
        .bind(id)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(source["protocolApplied"][0]["doseNumberPositiveInt"], -1);
    Ok(())
}

#[tokio::test]
async fn unknown_archive_privacy_labels_keep_the_file_restricted() -> R {
    let env = env().await?;
    let mut c = env.db.pool.acquire().await?;
    let from = new_profile(&mut c, "Synthetic origin").await?;
    let mut lines = export_fhir(&env, from).await?;
    lines.push(json!({"resourceType":"Condition","id":"held",
        "code":{"text":"Synthetic visit","coding":[{"system":"http://snomed.info/sct","code":"900000052"}]},
        "meta":{"tag":[{"system":"urn:ownhealth:sensitivity","code":"future"}]}}));
    let (_, summary) = import_fresh(&env, "Synthetic copy", &lines).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1));
    let document = Uuid::parse_str(&summary.document_id)?;
    assert!(ownhealth_core::documents::document_is_sensitive(&mut c, document).await?);
    Ok(())
}
