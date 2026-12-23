
use std::fs;
use std::path::Path;

use chrono::{NaiveDate, TimeZone, Utc};
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::config::Settings;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::synthetic;
use ownhealth_ops::verify_restore;
use ownhealth_rules::{build_state, state_hash};
use serde_json::{Value, json};
use uuid::Uuid;

type R = anyhow::Result<()>;

struct Child {
    db: TestDb,
    settings: Settings,
    lucia: Uuid,
}

/// Lucía takes mercaptopurine, and two files of hers hold the same TPMT finding.
async fn child(dir: &Path, hidden_is_newer: bool) -> anyhow::Result<Child> {
    ownhealth_ops::register();
    let db = TestDb::new().await?;
    let settings = db.settings(dir)?;
    let blobs = BlobStore::for_settings(&settings)?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let lucia = fam.profile("lucia");
    sqlx::query("insert into src (id, profile_id, kind, actor_kind) values ('src_med', $1, 'manual', 'user')")
        .bind(lucia)
        .execute(&mut *c)
        .await?;
    sqlx::query(
        "insert into medication_statement (profile_id, name, ingredient, started, src_id, fhir) \
         values ($1, 'Mercaptopurine', 'mercaptopurine', '2026-01-02', 'src_med', '{}')",
    )
    .bind(lucia)
    .execute(&mut *c)
    .await?;
    // a lab result carries the version of the rules that read it, and the hash covers it
    let lab = ObservationIn::from_json(json!({
        "profile_id": lucia, "category": "laboratory", "printed_name": "LDL", "printed_value": "96",
        "printed_unit": "mg/dL", "value_num": "96", "loinc": "13457-7", "alias_group": "ldl_c", "unit_ucum": "mg/dL",
        "value_canonical": "96", "unit_canonical": "mg/dL", "interpretation": "N",
        "derivation_version": ownhealth_normalize::derivation_version(), "effective_at": "2026-03-02T08:00:00+00:00",
    }))?;
    let mut by = SrcIn::new("manual");
    by.profile_id = Some(lucia);
    commit_observation(&mut c, &lab, &SrcRef::New(by), CommitOptions::new("person")).await?;
    let mut facts = synthetic::lucia_facts();
    if let Some(all) = facts["facts"].as_array_mut() {
        all.retain(|f| f["gene"] == "TPMT");
    }
    let mut docs = Vec::new();
    for (sample, day) in [("LR-01", 2), ("LR-02", 3)] {
        facts["subject"]["sample_id"] = json!(sample);
        // each file has its own quote, and the newer file the newer CPIC version, whose quote wins
        facts["provenance"]["db_versions"]["cpic"] = json!(format!("2026-1{}", day - 1));
        for g in facts["facts"][0]["drug_guidance"].as_array_mut().into_iter().flatten() {
            g["recommendation"] = json!(format!("Quote of {sample}"));
        }
        let at = Utc.with_ymd_and_hms(2026, 10, day, 8, 0, 0).single();
        let house = fam.household_id;
        docs.push(
            synthetic::seed_genome(&mut c, &blobs, house, lucia, &facts, &[], "g.json", at)
                .await?
                .0,
        );
    }
    let hidden = sqlx::query(
        "update genome_finding set carrier = true \
         where dataset_id in (select id from genome_dataset where document_id = $1)",
    )
    .bind(docs[usize::from(hidden_is_newer)])
    .execute(&mut *c)
    .await?;
    assert_eq!(hidden.rows_affected(), 1);
    drop(c);
    Ok(Child { db, settings, lucia })
}

async fn shown(db: &TestDb, profile: Uuid, day: NaiveDate) -> anyhow::Result<Value> {
    let mut c = db.pool.acquire().await?;
    let body = build_state(&mut c, profile, day, None).await?;
    assert_eq!(body["withheld"], json!({"sensitive": 0, "minor_rule": 1}));
    let flags = body["flags"].as_array().into_iter().flatten();
    assert_eq!(flags.filter(|f| f["gene"] == "TPMT").count(), 1, "{body:#}");
    Ok(body)
}

fn manifest(archive: &Path) -> anyhow::Result<Value> {
    Ok(serde_json::from_slice(&fs::read(archive.join("manifest.json"))?)?)
}

/// An empty database and data folder that can open the backup: the same secrets key and keyring folder.
async fn fresh(dir: &Path, key: Option<String>, keyring: &Path) -> anyhow::Result<(TestDb, Settings)> {
    let db = TestDb::empty().await?;
    let mut settings = db.settings(dir)?;
    settings.secrets_key = key;
    settings.keyring_dir = Some(keyring.to_path_buf());
    Ok((db, settings))
}

async fn round_trip(hidden_is_newer: bool) -> R {
    let dir = tempfile::tempdir()?;
    let live = child(&dir.path().join("live"), hidden_is_newer).await?;
    let archive = ownhealth_ops::backup(&live.settings, &dir.path().join("staging")).await?;
    let mut m = manifest(&archive)?;
    let day = NaiveDate::parse_from_str(m["as_of"].as_str().unwrap_or_default(), "%Y-%m-%d")?;
    let seen = shown(&live.db, live.lucia, day).await?;
    // The state as it was before #561, built without the code under test.
    let before = if hidden_is_newer {
        // the hidden copy wins: one hidden finding and nothing to show, as when both copies are hidden
        let mut tx = live.db.pool.begin().await?;
        sqlx::query("update genome_finding set carrier = true where profile_id = $1")
            .bind(live.lucia)
            .execute(&mut *tx)
            .await?;
        let body = build_state(&mut tx, live.lucia, day, None).await?;
        tx.rollback().await?;
        body
    } else {
        // the copy that shows wins: nothing counts as hidden
        let mut body = seen.clone();
        if let Some(b) = body.as_object_mut() {
            b.shift_remove("withheld");
        }
        body
    };
    let id = live.lucia.to_string();
    assert_eq!(m["state_hash"][&id], json!(state_hash(&before)?));
    assert_ne!(m["state_hash"][&id], seen["state_hash"]);

    let key = live.settings.secrets_key.clone();
    let keyring = live.settings.keyring_path();
    let (db, settings) = fresh(&dir.path().join("fresh"), key, &keyring).await?;
    let report = verify_restore(&settings, &archive).await?;
    assert_eq!(report["ok"], true, "{report:#}");
    // the check still tells one state from another: the hash of the state that shows is not accepted
    let right = std::mem::replace(&mut m["state_hash"][&id], seen["state_hash"].clone());
    fs::write(archive.join("manifest.json"), serde_json::to_vec(&m)?)?;
    let report = verify_restore(&settings, &archive).await?;
    assert_eq!(
        (&report["ok"], &report["profiles"][&id]["ok"]),
        (&json!(false), &json!(false))
    );
    m["state_hash"][&id] = right;
    fs::write(archive.join("manifest.json"), serde_json::to_vec(&m)?)?;

    let report = ownhealth_ops::restore(&settings, &archive).await?;
    assert_eq!(report["ok"], true, "{report:#}");
    // what a guardian sees after the restore is what they saw before, also in the stored states
    assert_eq!(shown(&db, live.lucia, day).await?, seen);
    let stored: Vec<Value> = sqlx::query_scalar("select body from state_snapshot where profile_id = $1")
        .bind(live.lucia)
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(stored, [seen]);
    Ok(())
}

#[tokio::test]
async fn a_newer_hidden_copy_keeps_the_backup_verifying_and_stays_hidden() -> R {
    round_trip(true).await
}

#[tokio::test]
async fn an_older_hidden_copy_keeps_the_backup_verifying_and_stays_hidden() -> R {
    round_trip(false).await
}
fn place(newer: bool) -> std::path::PathBuf {
    std::env::temp_dir().join(if newer { "old-hidden-newer" } else { "old-hidden-older" })
}
#[tokio::test]
async fn write_old() -> R {
    for newer in [true, false] {
        let dir = place(newer);
        let live = child(&dir.join("live"), newer).await?;
        let archive = ownhealth_ops::backup(&live.settings, &dir.join("staging")).await?;
        let mut c = live.db.pool.acquire().await?;
        let day = Utc::now().date_naive();
        let body = build_state(&mut c, live.lucia, day, None).await?;
        assert!(body["derivation"].as_str().unwrap_or_default().starts_with("norm-0.1.9+"), "{}", body["derivation"]);
        println!("OLD newer={newer} withheld={} flags={}", body["withheld"], body["flags"]);
        let facts = json!({"archive": archive, "key": live.settings.secrets_key, "keyring": live.settings.keyring_path(), "id": live.lucia});
        fs::write(dir.join("facts.json"), serde_json::to_vec(&facts)?)?;
    }
    Ok(())
}
async fn check(newer: bool) -> R {
    ownhealth_ops::register();
    let f: Value = serde_json::from_slice(&fs::read(place(newer).join("facts.json"))?)?;
    let s = |k: &str| f[k].as_str().unwrap_or_default().to_string();
    let archive = std::path::PathBuf::from(s("archive"));
    let dir = tempfile::tempdir()?;
    let (db, settings) = fresh(dir.path(), Some(s("key")), Path::new(&s("keyring"))).await?;
    let verified = verify_restore(&settings, &archive).await?;
    let restored = ownhealth_ops::restore(&settings, &archive).await?;
    println!("CURRENT {}", ownhealth_normalize::derivation_version());
    println!("CHECK newer={newer} verify={} restore={}", verified["ok"], restored["ok"]);
    println!("child verify={}", verified["profiles"][s("id")]);
    assert_eq!((&verified["ok"], &restored["ok"]), (&json!(true), &json!(true)), "old backup");
    ownhealth_core::migrate::migrate_embedded(&db.pool).await?;
    // new connections: a migration can change a row type that an open one has a plan for
    db.pool.close().await;
    let pool = sqlx::PgPool::connect(&db.url).await?;
    let mut c = pool.acquire().await?;
    let day = NaiveDate::parse_from_str(manifest(&archive)?["as_of"].as_str().unwrap_or_default(), "%Y-%m-%d")?;
    let body = build_state(&mut c, s("id").parse()?, day, None).await?;
    println!("SEEN newer={newer} withheld={} flags={}", body["withheld"], body["flags"]);
    assert_eq!(body["withheld"], json!({"sensitive": 0, "minor_rule": 1}));
    let q = ownhealth_genome::FindingsQuery {
        min_evidence: Some("E4"),
        ..Default::default()
    };
    let gate = ownhealth_genome::Gate::new(false, true);
    let found = ownhealth_genome::list_findings(&mut c, s("id").parse()?, &gate, &q).await?;
    let (own, hidden) = if newer { ("LR-01", "LR-02") } else { ("LR-02", "LR-01") };
    println!("QUOTE newer={newer} {}", found["findings"][0]["drug_guidance"]);
    let told = found["findings"].to_string();
    assert!(told.contains(&format!("Quote of {own}")), "own quote: {told}");
    assert!(!told.contains(&format!("Quote of {hidden}")), "hidden quote: {told}");
    Ok(())
}
#[tokio::test]
async fn check_hidden_newer() -> R { check(true).await }
#[tokio::test]
async fn check_hidden_older() -> R { check(false).await }
