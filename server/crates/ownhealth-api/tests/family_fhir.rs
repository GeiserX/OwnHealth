//! The Rivera pedigree as FHIR: the export writes FamilyMemberHistory.ndjson (every version, the
//! current one with the latest conditions), and importing it into a fresh profile gives back the same
//! relatives with nothing left unmapped.
//!
//! With `OWNHEALTH_FHIR_OUT=<dir>` the test also writes each exported resource as its own JSON file
//! there, for the HL7 validator job (.github/workflows/fhir-validate.yml).

use std::io::{Cursor, Read};

use ownhealth_core::access::{ProfileIn, create_household, create_profile, get_profile};
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::{DEMO_HOUSEHOLD, seed_demo};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::family::{self, FamilyCondition, LinkChange, Member, MemberIn};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::testing::TestDb;
use ownhealth_ingest_structured::fhir::{import_resources, read_entries};
use ownhealth_ops::export::export_profile;
use serde_json::Value;
use uuid::Uuid;

fn lines(bytes: &[u8]) -> anyhow::Result<Vec<Value>> {
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(serde_json::from_slice)
        .collect::<Result<_, _>>()?)
}

fn lifecycle(r: &Value) -> &str {
    r["meta"]["tag"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["system"] == "urn:ownhealth:lifecycle"))
        .and_then(|t| t["code"].as_str())
        .unwrap_or_default()
}

/// What a relative is, without ids, links or provenance.
fn essence(rows: &[Member]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|m| {
            format!(
                "{} {:?} {:?} {:?} {} {:?} {:?} {:?}",
                m.relationship,
                m.display_name,
                m.sex_at_birth,
                m.born_year,
                m.deceased,
                m.death_age,
                m.conditions.0,
                m.sensitivity
            )
        })
        .collect();
    out.sort();
    out
}

/// The profile's Patient and FamilyMemberHistory files from a real export.
async fn export_family(db: &TestDb, blobs: &BlobStore, profile: Uuid) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let mut tx = db.pool.begin().await?;
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let mut zip_bytes = Cursor::new(Vec::new());
    export_profile(&mut tx, blobs, profile, &mut zip_bytes, "zip").await?;
    tx.commit().await?;
    let mut z = zip::ZipArchive::new(Cursor::new(zip_bytes.into_inner()))?;
    let mut read = |name: &str| -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        z.by_name(name)?.read_to_end(&mut out)?;
        Ok(out)
    };
    Ok((read("fhir/Patient.ndjson")?, read("fhir/FamilyMemberHistory.ndjson")?))
}

/// Imports the two files into a fresh profile of a new household, for the same person as `from`.
async fn import_fresh(
    c: &mut sqlx::PgConnection,
    blobs: &BlobStore,
    from: Uuid,
    household: &str,
    ndjson: &[u8],
) -> anyhow::Result<(Uuid, ImportSummary)> {
    use sqlx::Connection;
    let mut tx = c.begin().await?;
    let c = &mut *tx;
    let row = get_profile(&mut *c, from).await?.expect("profile");
    let h = create_household(&mut *c, household).await?;
    let fresh = create_profile(
        &mut *c,
        &ProfileIn {
            household_id: h,
            slug: row.slug.clone(),
            display_name: row.display_name.clone(),
            relationship: Some("self".into()),
            birth_date: row.birth_date,
            sex_at_birth: row.sex_at_birth.clone(),
            country: Some("ES".into()),
            user_id: None,
            unit_pref: None,
        },
    )
    .await?;
    let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, ndjson)?;
    // The upload locks its profile, and the import of relatives in this same transaction takes the
    // household's history head: take the head first, as the import's own entry points do. In the app
    // the upload commits before its import job starts.
    ownhealth_core::family::shared::lock_history(&mut *c, h).await?;
    let doc = create_document(
        &mut *c,
        &NewDocument {
            filename: Some("FamilyMemberHistory.ndjson"),
            ..NewDocument::upload(h, Some(fresh), &sha, "application/fhir+ndjson", ndjson.len() as i64)
        },
    )
    .await?;
    let (_, entries) = read_entries(ndjson, true)?;
    let profile = get_profile(&mut *c, fresh).await?.expect("fresh");
    let (summary, identity) = import_resources(&mut *c, &entries, &profile, doc.id, "restore", None, "FHIR").await?;
    assert_eq!(identity, "matched");
    tx.commit().await?;
    Ok((fresh, summary))
}

/// `import_resources` in a transaction of its own, as the import job runs it.
async fn import_committed(
    c: &mut sqlx::PgConnection,
    entries: &[ownhealth_ingest_structured::fhir::Entry],
    profile: &ownhealth_core::access::Profile,
    document_id: Uuid,
    bundle_key: &str,
) -> anyhow::Result<ImportSummary> {
    use sqlx::Connection;
    let mut tx = c.begin().await?;
    let (summary, _) = import_resources(&mut tx, entries, profile, document_id, bundle_key, None, "FHIR").await?;
    tx.commit().await?;
    Ok(summary)
}

#[tokio::test]
async fn the_rivera_pedigree_exports_and_imports_back_with_nothing_dropped() -> anyhow::Result<()> {
    ownhealth_ops::register();
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let settings = db.settings(dir.path())?;
    let blobs = BlobStore::for_settings(&settings)?;
    assert!(seed_demo(&db.pool, &settings, &blobs, false).await?);
    let mut c = db.pool.acquire().await?;
    let alex: Uuid = sqlx::query_scalar(
        "select p.id from profile p join household h on h.id = p.household_id where h.name = $1 and p.slug = 'alex'",
    )
    .bind(DEMO_HOUSEHOLD)
    .fetch_one(&mut *c)
    .await?;
    let seeded = family::list(&mut c, alex, true).await?;
    assert_eq!(seeded.len(), 7);
    assert_eq!(seeded.iter().filter(|m| m.linked_profile_id.is_some()).count(), 3);

    // a later version of the father adds a condition: the export's current version must carry both
    let father = seeded.iter().find(|m| m.relationship == "FTH").expect("father");
    let mut m = MemberIn::new(alex, "FTH");
    m.born_year = father.born_year;
    m.death_age = father.death_age;
    m.conditions = father.conditions.0.clone();
    m.conditions.push(FamilyCondition {
        kind: "hypertension".into(),
        text: None,
        code_system: None,
        code: None,
        onset_age: Some(45),
        onset_approx: true,
        ..FamilyCondition::default()
    });
    // a coded kind with a detail: the detail is a note, the condition's name stays the kind's
    m.conditions.push(FamilyCondition {
        kind: "cancer_other".into(),
        text: Some("lung".into()),
        code_system: None,
        code: None,
        onset_age: Some(61),
        onset_approx: false,
        ..FamilyCondition::default()
    });
    let src = SrcRef::New(SrcIn::manual(None));
    let v2 = family::supersede(
        &mut c,
        father.id,
        &m,
        &src,
        "person",
        "added a condition",
        LinkChange::Keep,
    )
    .await?;
    // a relative with sensitivity tags: they must come back as the same tags
    let mut aunt = MemberIn::new(alex, "MAUNT");
    aunt.sensitivity = vec!["mental_health".into(), "reproductive".into()];
    family::add(&mut c, &aunt, &SrcRef::New(SrcIn::manual(None)), "person", None, None).await?;
    drop(c);

    let (patient_bytes, fmh_bytes) = export_family(&db, &blobs, alex).await?;
    let fmh = lines(&fmh_bytes)?;
    assert_eq!(fmh.len(), 9, "eight relatives and one superseded version");
    let current = fmh
        .iter()
        .find(|r| r["id"] == v2.id.to_string())
        .expect("the new version");
    assert_eq!(lifecycle(current), "current");
    assert_eq!(current["patient"]["reference"], format!("Patient/{alex}"));
    assert!(current.get("subject").is_none());
    let codes: Vec<&Value> = current["condition"]
        .as_array()
        .map(|c| c.iter().map(|c| &c["code"]["coding"][0]["code"]).collect())
        .unwrap_or_default();
    assert_eq!(codes, ["22298006", "38341003", "363346000"]);
    assert_eq!(current["condition"][1]["onsetString"], "~45");
    let cancer = &current["condition"][2];
    assert_eq!(cancer["code"]["text"], "cancer (other site)", "{cancer}");
    assert_eq!(cancer["note"][0]["text"], "lung", "{cancer}");
    let old = fmh
        .iter()
        .find(|r| r["id"] == father.id.to_string())
        .expect("the old version");
    assert_eq!(
        (lifecycle(old), old["condition"].as_array().map(Vec::len)),
        ("superseded", Some(1))
    );
    // HL7 has no label for reproductive alone: it goes out as SEX, and the exact tag rides in meta.tag
    let aunt_out = fmh
        .iter()
        .find(|r| r["relationship"]["coding"][0]["code"] == "MAUNT")
        .expect("the aunt");
    let security: Vec<&Value> = aunt_out["meta"]["security"]
        .as_array()
        .map(|s| s.iter().map(|s| &s["code"]).collect())
        .unwrap_or_default();
    assert_eq!(security, ["PSY", "SEX"]);
    let tags: Vec<&Value> = aunt_out["meta"]["tag"]
        .as_array()
        .map(|t| {
            t.iter()
                .filter(|t| t["system"] == "urn:ownhealth:sensitivity")
                .map(|t| &t["code"])
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(tags, ["mental_health", "reproductive"]);

    if let Ok(out) = std::env::var("OWNHEALTH_FHIR_OUT") {
        std::fs::create_dir_all(&out)?;
        for (i, r) in lines(&patient_bytes)?.iter().chain(fmh.iter()).enumerate() {
            let name = format!("{out}/{i:02}-{}.json", r["resourceType"].as_str().unwrap_or("Resource"));
            std::fs::write(name, serde_json::to_vec_pretty(r)?)?;
        }
    }

    // import the two files into a fresh profile for the same person
    let mut c = db.pool.acquire().await?;
    let mut ndjson = patient_bytes.clone();
    ndjson.extend_from_slice(&fmh_bytes);
    let (fresh, summary) = import_fresh(&mut c, &blobs, alex, "Restore test", &ndjson).await?;
    assert_eq!(
        (summary.accepted, summary.queued, summary.skipped),
        (8, 0, 1),
        "{summary:?}"
    );
    let unmapped: i64 =
        sqlx::query_scalar("select count(*) from review_item where profile_id = $1 and kind = 'fhir_unmapped'")
            .bind(fresh)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(unmapped, 0);
    let back = family::list(&mut c, fresh, true).await?;
    let now = family::list(&mut c, alex, true).await?;
    assert_eq!(essence(&back), essence(&now));
    // importing the same file again adds nothing
    let profile = get_profile(&mut c, fresh).await?.expect("fresh");
    let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &ndjson)?;
    let doc2 = create_document(
        &mut c,
        &NewDocument {
            filename: Some("again.ndjson"),
            ..NewDocument::upload(
                profile.household_id,
                Some(fresh),
                &sha,
                "application/fhir+ndjson",
                ndjson.len() as i64,
            )
        },
    )
    .await?;
    let (_, entries) = read_entries(&ndjson, true)?;
    let again = import_committed(&mut c, &entries, &profile, doc2.id, "restore").await?;
    assert_eq!((again.accepted, again.queued), (0, 0), "{again:?}");

    // a second hop: a relative removed in the restored profile stays removed in the next one
    let sister = back.iter().find(|m| m.relationship == "SIS").expect("sister");
    family::retract(&mut c, sister.id, "not my sister").await?;
    drop(c);
    let (patient2, fmh2) = export_family(&db, &blobs, fresh).await?;
    let mut ndjson2 = patient2;
    ndjson2.extend_from_slice(&fmh2);
    let mut c = db.pool.acquire().await?;
    let (third, _) = import_fresh(&mut c, &blobs, fresh, "Second restore", &ndjson2).await?;
    let third_rows = family::list(&mut c, third, true).await?;
    assert!(
        third_rows.iter().all(|m| m.relationship != "SIS"),
        "the removed sister came back"
    );
    assert_eq!(essence(&third_rows), essence(&family::list(&mut c, fresh, true).await?));
    Ok(())
}

#[tokio::test]
async fn a_1_0_1_archive_restores_a_coded_other_condition() -> anyhow::Result<()> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let f = ownhealth_core::demo::create_rivera_family(&mut c, "Legacy archive").await?;
    let alex = f.profile("alex");
    let profile = get_profile(&mut c, alex).await?.expect("alex");
    let archived_profile = Uuid::from_u128(1);
    // The Patient.ndjson and FamilyMemberHistory.ndjson entries from the v1.0.1 export format.
    let patient = serde_json::json!({
        "resourceType": "Patient",
        "id": archived_profile,
        "name": [{"text": profile.display_name}],
        "birthDate": profile.birth_date,
        "gender": profile.sex_at_birth,
        "address": [{"country": profile.country}]
    });
    let relative = serde_json::json!({
        "resourceType": "FamilyMemberHistory",
        "id": Uuid::from_u128(2),
        "status": "completed",
        "patient": {"reference": format!("Patient/{archived_profile}")},
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "MTH"}], "text": "mother"},
        "meta": {
            "source": "urn:ownhealth:src:00000000000000000000000000000000",
            "tag": [{"system": "urn:ownhealth:lifecycle", "code": "current"}]
        },
        "condition": [{
            "code": {"coding": [{"system": "http://hl7.org/fhir/sid/icd-10", "code": "J45.9"}], "text": "asthma"}
        }]
    });
    let ndjson = format!("{patient}\n{relative}\n");
    let (fresh, summary) = import_fresh(&mut c, &blobs, alex, "Restore 1.0.1", ndjson.as_bytes()).await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    let restored = family::list(&mut c, fresh, true).await?;
    assert_eq!(restored.len(), 1);
    assert_eq!(
        restored[0].conditions.0,
        [FamilyCondition {
            kind: "other".into(),
            text: Some("asthma".into()),
            code_system: Some("icd10".into()),
            code: Some("J45.9".into()),
            onset_age: None,
            onset_approx: false,
            ..FamilyCondition::default()
        }]
    );
    Ok(())
}

#[tokio::test]
async fn a_legacy_family_snapshot_exports_the_condition_name_and_detail() -> anyhow::Result<()> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let f = ownhealth_core::demo::create_rivera_family(&mut c, "Legacy family snapshots").await?;
    let alex = f.profile("alex");
    let mut member = MemberIn::new(alex, "MTH");
    member.conditions.push(FamilyCondition {
        kind: "cancer_other".into(),
        text: Some("lung".into()),
        code_system: Some("snomed".into()),
        code: Some("363346000".into()),
        onset_age: Some(61),
        onset_approx: true,
        ..FamilyCondition::default()
    });
    // OwnHealth 1.0.1 wrote the condition detail directly into code.text.
    member.fhir = Some(serde_json::json!({
        "resourceType": "FamilyMemberHistory",
        "status": "completed",
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "MTH"}]},
        "condition": [{
            "code": {"coding": [{"system": family::SNOMED, "code": "363346000"}], "text": "lung"},
            "onsetString": "~61"
        }]
    }));
    let manual = SrcRef::New(SrcIn::manual(None));
    let local = family::add(&mut c, &member, &manual, "person", None, None).await?;

    // Accepting a received FHIR resource in review also sets accepted_by to person.
    let raw = member.fhir.as_ref().expect("snapshot").clone();
    let mut imported = raw.clone();
    imported["id"] = serde_json::json!("external-relative");
    imported["patient"] = serde_json::json!({"reference": "Patient/external"});
    member.fhir = Some(imported.clone());
    let mut src = SrcIn::new("fhir_import");
    src.import_ref = Some("test/FamilyMemberHistory/external-relative".into());
    let imported_record = family::add(&mut c, &member, &SrcRef::New(src), "person", None, None).await?;
    drop(c);

    let (_, fmh) = export_family(&db, &blobs, alex).await?;
    let rows = lines(&fmh)?;
    let updated = rows.iter().find(|r| r["id"] == local.id.to_string()).expect("local");
    assert_eq!(
        updated["condition"][0]["code"]["text"], "cancer (other site)",
        "{updated}"
    );
    assert_eq!(updated["condition"][0]["note"][0]["text"], "lung");
    assert_eq!(updated["condition"][0]["onsetString"], "~61");
    let external = rows.iter().find(|r| r["id"] == "external-relative").expect("external");
    assert_eq!(external["condition"], imported["condition"]);
    // the relative names the exported Patient, not the one of the file it came from
    assert_eq!(
        external["patient"]["reference"],
        format!("Patient/{alex}"),
        "{external}"
    );
    assert!(
        external["meta"]["tag"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|tag| {
                tag["system"] == "urn:ownhealth:family-member-id" && tag["code"] == imported_record.id.to_string()
            }))
    );

    let stored: Value = sqlx::query_scalar("select fhir from family_member where id = $1")
        .bind(local.id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(stored, raw);
    Ok(())
}

#[tokio::test]
async fn an_edit_made_in_review_is_what_the_export_carries() -> anyhow::Result<()> {
    ownhealth_ops::register();
    ownhealth_ingest_structured::register();
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let settings = db.settings(dir.path())?;
    let blobs = BlobStore::for_settings(&settings)?;
    assert!(seed_demo(&db.pool, &settings, &blobs, false).await?);
    let mut c = db.pool.acquire().await?;
    let (alex, user): (Uuid, Uuid) = sqlx::query_as(
        "select p.id, p.user_id from profile p join household h on h.id = p.household_id \
         where h.name = $1 and p.slug = 'alex'",
    )
    .bind(DEMO_HOUSEHOLD)
    .fetch_one(&mut *c)
    .await?;
    // no Patient in the file: the identity is not matched, so the relative waits in review
    let fmh = br#"{"resourceType":"FamilyMemberHistory","id":"uncle-1","status":"completed","patient":{"reference":"Patient/x"},"relationship":{"coding":[{"system":"http://terminology.hl7.org/CodeSystem/v3-RoleCode","code":"PUNCLE"}]},"bornDate":"1948"}"#;
    let profile = get_profile(&mut c, alex).await?.expect("alex");
    let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, fmh)?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("uncle.ndjson"),
            ..NewDocument::upload(
                profile.household_id,
                Some(alex),
                &sha,
                "application/fhir+ndjson",
                fmh.len() as i64,
            )
        },
    )
    .await?;
    let (_, entries) = read_entries(fmh, true)?;
    let summary = import_committed(&mut c, &entries, &profile, doc.id, "upload").await?;
    assert_eq!(summary.queued, 1, "{summary:?}");
    let item: Uuid = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and kind = 'fhir_unmapped' and status = 'open' \
         and payload->>'projection' = 'family_member'",
    )
    .bind(alex)
    .fetch_one(&mut *c)
    .await?;
    let ids = ownhealth_core::review::accept(&mut c, item, user, Some(&serde_json::json!({"born_year": 1950}))).await?;
    let stored: Value = sqlx::query_scalar("select fhir from family_member where id = $1")
        .bind(ids[0])
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(stored["bornDate"], "1950", "{stored}");
    Ok(())
}

#[tokio::test]
async fn family_vital_details_and_sources_round_trip_through_a_profile_archive() -> anyhow::Result<()> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let f = ownhealth_core::demo::create_rivera_family(&mut c, "Fernfield archive").await?;
    let alex = f.profile("alex");
    let mut m = MemberIn::new(alex, "GGRFTH");
    m.display_name = Some("Aren Fernfield".into());
    m.born_date = Some("1882-04".into());
    m.born_place = Some("Brindle Fen".into());
    m.death_date = Some("1963".into());
    m.death_place = Some("Thimble Reach".into());
    m.death_age = Some(80);
    m.notes = Some("Birth place: documented in the registry index.".into());
    m.conditions.push(FamilyCondition {
        kind: "mi".into(),
        text: Some("Source: hospital register".into()),
        source_note: Some("Liora Fernfield · 2001-04-13 · read from the register".into()),
        contributed_to_death: Some(true),
        ..FamilyCondition::default()
    });
    let member = family::add(&mut c, &m, &SrcRef::New(SrcIn::manual(None)), "person", None, None).await?;
    let bytes = b"Fernfield certificate fixture";
    let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, bytes)?;
    let document = create_document(
        &mut c,
        &NewDocument {
            filename: Some("fernfield.pdf"),
            ..NewDocument::upload(f.household_id, Some(alex), &sha, "application/pdf", bytes.len() as i64)
        },
    )
    .await?
    .id;
    family::change_documents(&mut c, member.id, &[document], &[], true).await?;
    drop(c);

    let (patient, fmh) = export_family(&db, &blobs, alex).await?;
    let resources = lines(&fmh)?;
    assert_eq!(resources[0]["bornDate"], "1882-04");
    assert_eq!(resources[0]["deceasedDate"], "1963");
    assert_eq!(resources[0]["condition"][0]["contributedToDeath"], true);
    assert_eq!(resources[0]["patient"]["reference"], format!("Patient/{alex}"));
    assert_eq!(resources[0]["note"][0]["text"], "OwnHealth birth place: Brindle Fen");
    let mut tx = db.pool.begin().await?;
    let mut out = Cursor::new(Vec::new());
    let manifest = export_profile(&mut tx, &blobs, alex, &mut out, "zip").await?;
    assert_eq!(manifest["counts"]["ownhealth/family_member_document"], 1);
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let mut links = Vec::new();
    zip.by_name("ownhealth/family_member_document.ndjson")?
        .read_to_end(&mut links)?;
    let row = &lines(&links)?[0];
    assert_eq!(row["family_member_id"], serde_json::json!(member.id));
    assert_eq!(row["document_id"], serde_json::json!(document));
    tx.commit().await?;

    let mut c = db.pool.acquire().await?;
    let (fresh, summary) = import_fresh(&mut c, &blobs, alex, "Fernfield restore", &[patient, fmh].concat()).await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    let rows = family::list(&mut c, fresh, true).await?;
    let row = &rows[0];
    assert_eq!(row.born_precision, Some(family::DatePrecision::Month));
    assert_eq!(row.death_precision, Some(family::DatePrecision::Year));
    assert_eq!(row.born_year, Some(1882));
    assert_eq!(row.death_age, Some(80));
    assert_eq!(row.born_place, m.born_place);
    assert_eq!(row.death_place, m.death_place);
    assert_eq!(row.notes, m.notes);
    assert_eq!(row.conditions.0[0].source_note, m.conditions[0].source_note);
    assert_eq!(row.conditions.0[0].text, m.conditions[0].text);
    assert_eq!(row.conditions.0[0].contributed_to_death, Some(true));
    Ok(())
}

/// An archive that exported a shared relative carries the shared tag, and importing it into another
/// household restores the relative as a shared relative there (#305). The tag names an ancestor of
/// the first household, which the import never touches.
#[tokio::test]
async fn tagged_fhir_import_restores_a_shared_relative_in_the_selected_household() -> anyhow::Result<()> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let demo = ownhealth_core::demo::create_rivera_family(&mut c, "Valegrove family").await?;
    let alex = demo.profile("alex");
    let mut member = MemberIn::new(alex, "GGRPRN");
    member.death_date = Some("1943".into());
    member.notes = Some("Willow Sound registry reference WS-8.".into());
    let original = family::ancestors::create(
        &mut c,
        &member,
        &SrcRef::New(SrcIn::manual(None)),
        "person",
        Some(demo.user("alex")),
    )
    .await?;
    let original_ancestor = family::get(&mut c, original.id).await?.and_then(|m| m.ancestor_id);
    drop(c);
    let (patient, relatives) = export_family(&db, &blobs, alex).await?;
    let tags = lines(&relatives)?[0]["meta"]["tag"].clone();
    assert!(
        tags.as_array()
            .is_some_and(|tags| tags.iter().any(|tag| tag["system"] == family::ancestors::FHIR_TAG)),
        "the export marks the shared relative: {tags}"
    );
    let shared = async |db: &TestDb| -> anyhow::Result<(i64, i64)> {
        Ok(sqlx::query_as(
            "select (select count(*) from family_ancestor), (select count(*) from family_ancestor_revision)",
        )
        .fetch_one(&db.pool)
        .await?)
    };
    let before = shared(&db).await?;
    let bytes = [patient, relatives].concat();
    let mut c = db.pool.acquire().await?;
    let (restored, summary) = import_fresh(&mut c, &blobs, alex, "Valegrove restore", &bytes).await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    let rows = family::list(&mut c, restored, true).await?;
    assert_eq!(rows.len(), 1);
    let restored_ancestor = rows[0].ancestor_id.expect("the tagged relative restores as shared");
    assert_ne!(Some(restored_ancestor), original_ancestor);
    let household: Uuid = sqlx::query_scalar("select household_id from family_ancestor where id = $1")
        .bind(restored_ancestor)
        .fetch_one(&mut *c)
        .await?;
    let restored_household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(restored)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(
        household, restored_household,
        "the restored relative lives in the selected household"
    );
    assert_eq!(rows[0].notes, member.notes);
    assert_eq!(rows[0].death_date, member.death_date);
    drop(c);
    assert_eq!(
        shared(&db).await?,
        (before.0 + 1, before.1),
        "one new shared relative, and no revision"
    );
    Ok(())
}

/// A held FHIR update that names a shared relative (only a build that shared imports could queue
/// one) is refused for every reviewer, as v1.0.4 refuses to supersede a shared row, and the shared
/// relative keeps its facts and its revision.
#[tokio::test]
async fn a_held_fhir_update_of_a_shared_relative_is_refused() -> anyhow::Result<()> {
    use ownhealth_core::access::set_grant;
    use ownhealth_core::demo::create_rivera_family;
    use ownhealth_core::review::{ReviewItemIn, accept, create_item};
    use serde_json::json;
    ownhealth_ingest_structured::register();
    let db = TestDb::new().await?;
    let mut conn = db.pool.acquire().await?;
    let demo = create_rivera_family(&mut conn, "Fenreach synthetic household").await?;
    let alex = demo.profile("alex");
    let owner = demo.user("alex");
    let reviewer = demo.user("sam");
    set_grant(&mut conn, reviewer, alex, "caregiver", None, None, None).await?;
    let src = SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(owner))
    };
    let mut member = MemberIn::new(alex, "GGRMTH");
    member.deceased = true;
    member.notes = Some("Fictional original note".into());
    let added = family::ancestors::create(&mut conn, &member, &SrcRef::New(src.clone()), "person", Some(owner)).await?;
    let original = family::get(&mut conn, added.id).await?.expect("shared member");
    member.notes = Some("Fictional supplied correction".into());
    let item = create_item(
        &mut conn,
        &ReviewItemIn {
            kind: "fhir_unmapped".into(),
            profile_id: Some(alex),
            household_id: Some(demo.household_id),
            payload: json!({
                "projection":"family_member", "supersedes":added.id, "member":member, "src":src,
            }),
            ..ReviewItemIn::default()
        },
    )
    .await?;

    for user in [reviewer, owner] {
        let mut tx = db.pool.begin().await?;
        let result = accept(&mut tx, item, user, None).await;
        assert!(
            matches!(&result, Err(ownhealth_core::Error::Invalid(message))
                if message == "a shared ancestor must be corrected through its editor access"),
            "{result:?}"
        );
        tx.rollback().await?;
    }
    let after = family::get(&mut conn, added.id).await?.expect("shared relative");
    assert_eq!(after.notes, original.notes);
    assert_eq!(after.ancestor_revision, original.ancestor_revision);
    let authored: i64 = sqlx::query_scalar("select count(distinct change_set) from family_authored_change")
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(authored, 1, "only the creation's change set");
    Ok(())
}

/// Deleting the profile that first accepted a version keeps that version's first rank (#305,
/// mutants M4 and M6): Sam's file accepts version 1, Lucía's file brings version 2, which Sam
/// approves, and then a copy of version 1. After Sam's profile goes, Lucía still sees version 2.
#[tokio::test]
async fn deleting_the_first_accepter_keeps_each_versions_first_rank() -> anyhow::Result<()> {
    // This test's assertions carry the marker `scripts/family-mutants.sh` requires (finding 15 of
    // the #305 round-2 review): a setup error is never a kill.
    macro_rules! assert_eq {
        ($a:expr, $b:expr $(,)?) => {
            ::std::assert_eq!($a, $b, "MUTANT-CAUGHT")
        };
        ($a:expr, $b:expr, $($arg:tt)+) => {
            ::std::assert_eq!($a, $b, "MUTANT-CAUGHT: {}", format_args!($($arg)+))
        };
    }
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::family::intake;
    use serde_json::json;
    ownhealth_ingest_structured::register();
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut tx = db.pool.begin().await?;
    intake::install_sql_mutants(&mut tx).await?;
    // Several uploads and imports share this one transaction, where the app runs each in its own:
    // lock rows the way the demo seed does.
    ownhealth_core::lock_set::own_rows_only(&mut tx).await?;
    let fam = ownhealth_core::demo::create_rivera_family(&mut tx, "Fernhollow synthetic household").await?;
    let (sam, lucia, editor) = (fam.profile("sam"), fam.profile("lucia"), fam.user("sam"));
    let upload = async |tx: &mut sqlx::PgConnection,
                        profile: Uuid,
                        version: &str,
                        died: &str|
           -> anyhow::Result<(Uuid, ImportSummary)> {
        let person = get_profile(&mut *tx, profile).await?.expect("profile");
        let bundle = json!({"resourceType": "Bundle", "type": "collection", "id": Uuid::new_v4().to_string(), "entry": [
            {"resource": {"resourceType": "Patient", "id": "subject", "name": [{"text": person.display_name}],
                "birthDate": person.birth_date,
                "identifier": [{"system": "urn:synthetic-register", "value": "synthetic-shared"}]}},
            {"fullUrl": "https://fhir.synthetic.example/r4/FamilyMemberHistory/tomas", "resource": {
                "resourceType": "FamilyMemberHistory", "id": "tomas", "status": "completed",
                "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": died,
                "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
                "meta": {"versionId": version, "tag": [{"system": family::ancestors::FHIR_TAG, "code": "tomas"}]}}}
        ]});
        let bytes = serde_json::to_vec(&bundle)?;
        let sha = blobs.put_bytes(BlobOwner::Profile(profile), &bytes)?;
        // Upload and import share this transaction: the history head comes before the upload's
        // profile lock (see `import_fresh`).
        ownhealth_core::family::shared::lock_history(&mut *tx, fam.household_id).await?;
        let doc = create_document(
            &mut *tx,
            &NewDocument {
                filename: Some("relatives.json"),
                ..NewDocument::upload(
                    fam.household_id,
                    Some(profile),
                    &sha,
                    "application/fhir+json",
                    bytes.len() as i64,
                )
            },
        )
        .await?;
        let summary = ownhealth_ingest_structured::fhir::import_fhir(&mut *tx, &blobs, doc.id).await?;
        Ok((doc.id, summary))
    };
    let death = async |tx: &mut sqlx::PgConnection| -> anyhow::Result<Option<String>> {
        Ok(family::list(tx, lucia, true)
            .await?
            .into_iter()
            .find(|m| m.ancestor_id.is_some())
            .and_then(|m| m.death_date))
    };
    // Sam's file makes the shared relative, so Sam is its editor and a guardian of Lucía
    let (_, first) = upload(&mut tx, sam, "1", "1951").await?;
    assert_eq!((first.accepted, first.queued), (1, 0), "{first:?}");
    let (v2, held) = upload(&mut tx, lucia, "2", "1952").await?;
    assert_eq!((held.accepted, held.queued), (0, 1), "{held:?}");
    let item: Uuid = sqlx::query_scalar("select id from review_item where document_id = $1 and status = 'open'")
        .bind(v2)
        .fetch_one(&mut *tx)
        .await?;
    let queued = ownhealth_core::review::get_item(&mut tx, item).await?.expect("item");
    let preview = intake::preview(&mut tx, &queued, editor, None).await?;
    let edits = json!({"digest_seen": preview["digest"]});
    ownhealth_core::review::accept(&mut tx, item, editor, Some(&edits)).await?;
    assert_eq!(death(&mut tx).await?.as_deref(), Some("1952"));
    let (_, copy) = upload(&mut tx, lucia, "1", "1951").await?;
    assert_eq!((copy.accepted, copy.queued), (1, 0), "{copy:?}");
    assert_eq!(
        death(&mut tx).await?.as_deref(),
        Some("1952"),
        "a copy of version 1 keeps its first rank"
    );
    ownhealth_auth::household::delete_profile(&mut tx, sam).await?;
    assert_eq!(
        death(&mut tx).await?.as_deref(),
        Some("1952"),
        "version 1 keeps its first rank after its first accepter is deleted"
    );
    Ok(())
}

#[test]
fn ordinary_and_legacy_fhir_annotations_keep_their_meaning() -> anyhow::Result<()> {
    use ownhealth_ingest_structured::fhir::mapping::{Mapped, family_member_history};
    use serde_json::json;
    let mut member = MemberIn::new(Uuid::nil(), "FTH");
    member.conditions.push(FamilyCondition {
        kind: "mi".into(),
        ..FamilyCondition::default()
    });
    let mut resource = family::fhir(&member)?;
    resource["deceasedBoolean"] = json!(false);
    resource["note"] = json!([{"text":"OwnHealth death place: no entry in the fictional register"}]);
    resource["condition"][0]["note"] = json!([{"text":"Source: fictional hospital register"}]);
    let Mapped::Family { member, .. } = family_member_history(&resource, Uuid::nil()) else {
        anyhow::bail!("legacy example must map");
    };
    assert!(!member.deceased);
    assert_eq!(member.death_place, None);
    assert_eq!(
        member.notes.as_deref(),
        Some("OwnHealth death place: no entry in the fictional register")
    );
    assert_eq!(
        member.conditions[0].text.as_deref(),
        Some("Source: fictional hospital register")
    );
    assert_eq!(member.conditions[0].source_note, None);
    Ok(())
}

#[test]
fn oversized_external_fhir_annotations_do_not_discard_the_relative() -> anyhow::Result<()> {
    use ownhealth_ingest_structured::fhir::mapping::{Mapped, family_member_history};
    use serde_json::json;
    let text = "a".repeat(family::MAX_NOTES_CHARS + 1);
    let resource = json!({
        "resourceType": "FamilyMemberHistory", "status":"completed",
        "relationship":{"coding":[{"system":family::ROLE_CODE, "code":"FTH"}]},
        "note": [{"text":text}, {"text":"Fictional member note"}],
        "condition": [{"code":{"text":"Fictional condition example"},
                       "note":[{"text":text}, {"text":"Fictional condition source"}]}]
    });
    let mapped = family_member_history(&resource, Uuid::nil());
    let Mapped::Family { member, .. } = mapped else {
        anyhow::bail!("oversized annotations must not make the whole relative unmappable: {mapped:?}");
    };
    assert_eq!(member.fhir.as_ref(), Some(&resource));
    assert_eq!(member.notes.as_deref(), Some("Fictional member note"));
    assert_eq!(
        member.conditions[0].source_note.as_deref(),
        Some("Fictional condition source")
    );
    Ok(())
}

#[tokio::test]
async fn fractional_sub_year_deceased_age_never_emits_zero_after_notes_edit() -> anyhow::Result<()> {
    use ownhealth_ingest_structured::fhir::mapping::{Mapped, family_member_history};
    use serde_json::json;

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let household = create_household(&mut tx, "Synthetic Age Test").await?;
    let alex = create_profile(
        &mut tx,
        &ProfileIn {
            household_id: household,
            slug: "alex".into(),
            display_name: "Alex".into(),
            relationship: Some("self".into()),
            birth_date: None,
            sex_at_birth: None,
            country: Some("ES".into()),
            user_id: None,
            unit_pref: None,
        },
    )
    .await?;

    let resource = json!({
        "resourceType": "FamilyMemberHistory",
        "status": "completed",
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "BRO"}]},
        "name": "Fictional Infant Brother",
        "deceasedAge": {
            "value": 9,
            "unit": "mo",
            "system": "http://unitsofmeasure.org",
            "code": "mo"
        }
    });
    let Mapped::Family { member, .. } = family_member_history(&resource, alex) else {
        anyhow::bail!("expected Mapped::Family");
    };
    assert_eq!(member.death_age, Some(0));
    assert!(member.deceased);

    let src = SrcRef::New(
        SrcIn {
            import_ref: Some("synthetic-fhir#1".into()),
            ..SrcIn::new("fhir_import")
        }
        .validate()?,
    );
    let created = family::add(&mut tx, &member, &src, "import", None, None).await?;

    // Perform a notes-only edit (rebuilds FHIR from stored fields, as PATCH /family/{id} does).
    let mut edited = member.clone();
    edited.fhir = None;
    edited.notes = Some("Updated synthetic note only".into());
    let updated = family::supersede(
        &mut tx,
        created.id,
        &edited,
        &SrcRef::New(SrcIn::new("manual").validate()?),
        "person",
        "notes clarification",
        LinkChange::Keep,
    )
    .await?;

    let stored = family::get(&mut tx, updated.id).await?.expect("updated member");
    assert_eq!(stored.death_age, Some(0));
    assert!(stored.deceased);
    assert_eq!(stored.notes.as_deref(), Some("Updated synthetic note only"));

    let stored_fhir: serde_json::Value = sqlx::query_scalar("select fhir from family_member where id = $1")
        .bind(updated.id)
        .fetch_one(&mut *tx)
        .await?;
    assert!(
        stored_fhir.get("deceasedAge").is_none(),
        "FHIR R4 Age.value must be positive; must never emit deceasedAge=0: {stored_fhir}"
    );
    assert!(stored_fhir.get("deceasedBoolean").is_none());
    assert_eq!(stored_fhir["deceasedRange"]["low"]["value"], 0);
    assert_eq!(stored_fhir["deceasedRange"]["high"]["value"], 1);
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn sub_year_death_and_onset_age_zero_round_trip_through_fhir_export_and_import() -> anyhow::Result<()> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let hh = create_household(&mut tx, "Synthetic").await?;
    let alex = create_profile(
        &mut tx,
        &ProfileIn {
            household_id: hh,
            slug: "alex".into(),
            display_name: "Alex Synthetic".into(),
            relationship: Some("self".into()),
            birth_date: Some(chrono::NaiveDate::from_ymd_opt(1985, 6, 1).expect("date")),
            sex_at_birth: Some("female".into()),
            country: Some("ES".into()),
            user_id: None,
            unit_pref: None,
        },
    )
    .await?;

    let mut brother = MemberIn::new(alex, "BRO");
    brother.display_name = Some("Fictional Infant Brother".into());
    brother.deceased = true;
    brother.death_age = Some(0);
    brother.conditions = vec![
        FamilyCondition {
            kind: "other".into(),
            text: Some("synthetic septal defect".into()),
            code_system: None,
            code: None,
            onset_age: Some(0),
            onset_approx: false,
            source_note: None,
            contributed_to_death: Some(true),
        },
        FamilyCondition {
            kind: "hypertension".into(),
            text: None,
            code_system: None,
            code: None,
            onset_age: Some(0),
            onset_approx: true,
            source_note: None,
            contributed_to_death: None,
        },
    ];
    family::add(
        &mut tx,
        &brother,
        &SrcRef::New(SrcIn::new("manual").validate()?),
        "person",
        None,
        None,
    )
    .await?;
    tx.commit().await?;

    let (patient_bytes, fmh_bytes) = export_family(&db, &blobs, alex).await?;
    let exported = lines(&fmh_bytes)?;
    assert_eq!(exported.len(), 1, "{exported:?}");
    let r = &exported[0];
    assert!(r.get("deceasedAge").is_none(), "FHIR R4 Age must be positive: {r}");
    assert!(
        r.get("deceasedBoolean").is_none(),
        "expected deceasedRange, not deceasedBoolean: {r}"
    );
    assert_eq!(r["deceasedRange"]["low"]["value"], 0, "{r}");
    assert_eq!(r["deceasedRange"]["low"]["code"], "a", "{r}");
    assert_eq!(r["deceasedRange"]["high"]["value"], 1, "{r}");
    assert_eq!(r["deceasedRange"]["high"]["code"], "a", "{r}");

    let conds = r["condition"].as_array().expect("conditions");
    assert_eq!(conds.len(), 2, "{r}");
    assert!(conds[0].get("onsetAge").is_none(), "FHIR R4 Age must be positive: {r}");
    assert_eq!(conds[0]["onsetRange"]["low"]["value"], 0, "{r}");
    assert_eq!(conds[0]["onsetRange"]["low"]["code"], "a", "{r}");
    assert_eq!(conds[0]["onsetRange"]["high"]["value"], 1, "{r}");
    assert_eq!(conds[0]["onsetRange"]["high"]["code"], "a", "{r}");
    assert_eq!(
        r["deceasedRange"]["extension"][0]["url"],
        family::SUB_YEAR_AGE_EXTENSION,
        "{r}"
    );
    assert_eq!(r["deceasedRange"]["extension"][0]["valueBoolean"], true, "{r}");
    assert_eq!(
        conds[0]["onsetRange"]["extension"][0]["url"],
        family::SUB_YEAR_AGE_EXTENSION,
        "{r}"
    );
    assert_eq!(conds[0]["onsetRange"]["extension"][0]["valueBoolean"], true, "{r}");
    assert_eq!(conds[1]["onsetString"], "~0", "{r}");

    let mut c = db.pool.acquire().await?;
    let mut ndjson = patient_bytes;
    ndjson.extend_from_slice(&fmh_bytes);
    let (fresh, summary) = import_fresh(&mut c, &blobs, alex, "Sub-year restore", &ndjson).await?;
    assert_eq!(
        (summary.accepted, summary.queued, summary.skipped),
        (1, 0, 0),
        "{summary:?}"
    );

    let back = family::list(&mut c, fresh, true).await?;
    let now = family::list(&mut c, alex, true).await?;
    assert_eq!(back.len(), 1);
    assert!(back[0].deceased);
    assert_eq!(back[0].death_age, Some(0));
    assert_eq!(back[0].death_date, None);
    assert_eq!(back[0].conditions.len(), 2);
    assert_eq!(back[0].conditions[0].onset_age, Some(0));
    assert!(!back[0].conditions[0].onset_approx);
    assert_eq!(back[0].conditions[1].onset_age, Some(0));
    assert!(back[0].conditions[1].onset_approx);
    assert_eq!(essence(&back), essence(&now));
    Ok(())
}

#[tokio::test]
async fn unmarked_external_sub_year_range_is_not_imported_as_exact_age_zero() -> anyhow::Result<()> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let hh = create_household(&mut tx, "Synthetic").await?;
    let alex = create_profile(
        &mut tx,
        &ProfileIn {
            household_id: hh,
            slug: "alex".into(),
            display_name: "Alex Rivera".into(),
            birth_date: chrono::NaiveDate::from_ymd_opt(1985, 5, 15),
            ..ProfileIn::default()
        },
    )
    .await?;
    tx.commit().await?;

    let external_profile = Uuid::from_u128(10);
    let patient = serde_json::json!({
        "resourceType": "Patient",
        "id": external_profile,
        "name": [{"text": "Alex Rivera", "given": ["Alex"], "family": "Rivera"}],
        "birthDate": "1985-05-15",
    });
    let relative = serde_json::json!({
        "resourceType": "FamilyMemberHistory",
        "id": Uuid::from_u128(11),
        "status": "completed",
        "patient": {"reference": format!("Patient/{external_profile}")},
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "BRO"}], "text": "brother"},
        "deceasedRange": {
            "low": {"value": 0, "unit": "a", "system": "http://unitsofmeasure.org", "code": "a"},
            "high": {"value": 1, "unit": "a", "system": "http://unitsofmeasure.org", "code": "a"}
        },
        "condition": [{
            "code": {"coding": [{"system": family::SNOMED, "code": "38341003"}], "text": "Hypertension"},
            "onsetRange": {
                "low": {"value": 0, "unit": "mo", "system": "http://unitsofmeasure.org", "code": "mo"},
                "high": {"value": 12, "unit": "mo", "system": "http://unitsofmeasure.org", "code": "mo"}
            }
        }]
    });
    let ndjson = format!("{patient}\n{relative}\n");
    let mut c = db.pool.acquire().await?;
    let (fresh, summary) = import_fresh(&mut c, &blobs, alex, "External range", ndjson.as_bytes()).await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0), "{summary:?}");
    let back = family::list(&mut c, fresh, true).await?;
    assert_eq!(back.len(), 1);
    assert!(back[0].deceased, "external deceasedRange still marks relative deceased");
    assert_eq!(
        back[0].death_age, None,
        "unmarked external inclusive deceasedRange [0 a, 1 a] must not be read as exact age 0"
    );
    assert_eq!(back[0].conditions.len(), 1);
    assert_eq!(back[0].conditions[0].onset_age, Some(0));
    assert!(
        back[0].conditions[0].onset_approx,
        "unmarked external inclusive onsetRange [0 mo, 12 mo] must remain approximate"
    );
    Ok(())
}

/// The mutant job's proof that a run reached the database: it does the setup every family test
/// does and reads one row. `scripts/family-mutants.sh` counts a mutant as caught only when this
/// test passed in the same run, so a database that is down never counts as a kill.
#[tokio::test]
async fn mutant_canary_database_answers() -> anyhow::Result<()> {
    ownhealth_ingest_structured::register();
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    ownhealth_core::family::intake::install_sql_mutants(&mut tx).await?;
    ownhealth_core::demo::create_rivera_family(&mut tx, "Canary synthetic household").await?;
    let one: i32 = sqlx::query_scalar("select 1").fetch_one(&mut *tx).await?;
    assert_eq!(one, 1);
    Ok(())
}

/// A shared relative that is sensitive only because its file holds a sensitive record exports with a
/// generic restricted marker, and restores sensitive: a reader without sensitive access never sees
/// it in the restored household (#305 review round 4).
#[tokio::test]
async fn a_relative_sensitive_through_its_file_restores_sensitive() -> anyhow::Result<()> {
    use serde_json::json;
    ownhealth_ingest_structured::register();
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let demo = ownhealth_core::demo::create_rivera_family(&mut c, "Saltmere family").await?;
    let alex = demo.profile("alex");
    let person = get_profile(&mut c, alex).await?.expect("alex");
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "id": Uuid::new_v4().to_string(), "entry": [
        {"fullUrl": "https://fhir.synthetic.example/r4/Patient/subject", "resource": {
            "resourceType": "Patient", "id": "subject", "name": [{"text": person.display_name}],
            "birthDate": person.birth_date,
            "identifier": [{"system": "urn:synthetic-register", "value": "synthetic-saltmere"}]}},
        {"fullUrl": "https://fhir.synthetic.example/r4/FamilyMemberHistory/tomas", "resource": {
            "resourceType": "FamilyMemberHistory", "id": "tomas", "status": "completed",
            "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": "1951",
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
            "meta": {"tag": [{"system": family::ancestors::FHIR_TAG, "code": "tomas"}]}}},
        {"fullUrl": "https://fhir.synthetic.example/r4/Condition/c1", "resource": {
            "resourceType": "Condition", "id": "c1",
            "meta": {"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV"}]},
            "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
            "code": {"coding": [{"system": "http://snomed.info/sct", "code": "86406008"}]},
            "subject": {"reference": "Patient/subject"}}}]});
    let bytes = serde_json::to_vec(&bundle)?;
    let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), &bytes)?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("relatives.json"),
            ..NewDocument::upload(
                demo.household_id,
                Some(alex),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            )
        },
    )
    .await?;
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    ownhealth_ingest_structured::fhir::import_fhir(&mut tx, &blobs, doc.id).await?;
    tx.commit().await?;
    let rows = family::list(&mut c, alex, true).await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].ancestor_id.is_some(), "source row must be shared: {rows:?}");
    assert!(rows[0].sensitivity.is_empty(), "positive control: no label of its own");
    assert!(
        family::list(&mut c, alex, false).await?.is_empty(),
        "positive control: sensitive by its file"
    );
    drop(c);

    let (patient, relatives) = export_family(&db, &blobs, alex).await?;
    let exported_rows: Vec<Value> = std::str::from_utf8(&relatives)?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(exported_rows.len(), 1, "{exported_rows:?}");
    let exported = &exported_rows[0];
    let has_hl7_r = exported["meta"]["security"].as_array().is_some_and(|arr| {
        arr.iter().any(|c| {
            c.get("system").and_then(Value::as_str) == Some("http://terminology.hl7.org/CodeSystem/v3-Confidentiality")
                && c.get("code").and_then(Value::as_str) == Some("R")
        })
    });
    assert!(
        has_hl7_r,
        "exported restricted relative must carry HL7 confidentiality code R: {exported}"
    );
    let has_ownhealth_restricted = exported["meta"]["tag"].as_array().is_some_and(|arr| {
        arr.iter().any(|c| {
            c.get("system").and_then(Value::as_str) == Some("urn:ownhealth:sensitivity")
                && c.get("code").and_then(Value::as_str) == Some("restricted")
        })
    });
    assert!(
        has_ownhealth_restricted,
        "exported restricted relative must carry literal meta.tag urn:ownhealth:sensitivity/restricted: {exported}"
    );
    let mut c = db.pool.acquire().await?;
    let (restored, summary) =
        import_fresh(&mut c, &blobs, alex, "Saltmere restore", &[patient, relatives].concat()).await?;
    let back = family::list(&mut c, restored, true).await?;
    assert_eq!(back.len(), 1, "{summary:?}");
    assert!(
        back[0].ancestor_id.is_some(),
        "the restricted relative restores shared, not local: {back:?}"
    );
    assert!(
        back[0].sensitivity.is_empty(),
        "restoring a generic restriction must not invent a clinical sensitivity label: {back:?}"
    );
    assert!(
        family::list(&mut c, restored, false).await?.is_empty(),
        "the restored relative is readable without sensitive access"
    );
    Ok(())
}
