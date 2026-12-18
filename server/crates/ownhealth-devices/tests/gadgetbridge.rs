//! Gadgetbridge database import through the real job path: an upload-shaped payload, the
//! `import.gadgetbridge` handler, samples owned by the new document. The database is built here with
//! the table and column names Gadgetbridge's greenDAO schema uses (`GBDaoGenerator.java`), in WAL mode
//! as the app writes it. Synthetic data for Sam Rivera.

mod common;

use std::path::Path;

use chrono::{TimeZone, Utc};
use common::{Env, R};
use ownhealth_core::jobs::{self, EnqueueOptions};
use ownhealth_devices::gadgetbridge;
use rusqlite::Connection;
use serde_json::{Value, json};

const T0: i64 = 1_793_000_000; // 2026-10-26, seconds

fn build(path: &Path) -> rusqlite::Result<()> {
    let db = Connection::open(path)?;
    db.execute_batch(
        "pragma journal_mode = wal;
         create table DEVICE (_id integer primary key, NAME text not null, MANUFACTURER text not null,
           IDENTIFIER text not null unique, TYPE integer not null, TYPE_NAME text not null, MODEL text, ALIAS text);
         insert into DEVICE values (1, 'Amazfit Band 7', 'Huami', 'C8:0F:10:00:00:01', 0, 'AMAZFITBAND7', null, 'Pulsera de Sam');
         insert into DEVICE values (2, 'Mi Smart Scale 2', 'Xiaomi', 'C8:0F:10:00:00:02', 0, 'MISCALE2', null, null);
         create table HUAMI_EXTENDED_ACTIVITY_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           USER_ID integer not null, RAW_INTENSITY integer not null, STEPS integer not null, RAW_KIND integer not null,
           HEART_RATE integer not null, UNKNOWN1 integer, SLEEP integer, DEEP_SLEEP integer, REM_SLEEP integer,
           primary key (TIMESTAMP, DEVICE_ID));
         create table HUAMI_HEART_RATE_RESTING_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           UTC_OFFSET integer not null, HEART_RATE integer not null, primary key (TIMESTAMP, DEVICE_ID));
         create table HUAMI_SPO2_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           TYPE_NUM integer not null, SPO2 integer not null, primary key (TIMESTAMP, DEVICE_ID));
         create table HUAMI_SLEEP_RESPIRATORY_RATE_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           UTC_OFFSET integer not null, RATE integer not null, primary key (TIMESTAMP, DEVICE_ID));
         create table MI_SCALE_WEIGHT_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           USER_ID integer not null, WEIGHT_KG real not null, primary key (TIMESTAMP, DEVICE_ID));
         create table XIAOMI_SLEEP_STAGE_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           STAGE integer not null, primary key (TIMESTAMP, DEVICE_ID));
         create table HUAMI_STRESS_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           TYPE_NUM integer not null, STRESS integer not null, primary key (TIMESTAMP, DEVICE_ID));
         create view NOT_A_SAMPLE as select 1;",
    )?;
    // one day of minutes: steps on 600 of them, heart rate on all but the 255 / 0 "nothing measured"
    for m in 0..1440i64 {
        let steps = if (480..1080).contains(&m) { 10 + m % 50 } else { 0 };
        let hr = match m % 100 {
            0 => 255,
            1 => 0,
            _ => 55 + m % 60,
        };
        db.execute(
            "insert into HUAMI_EXTENDED_ACTIVITY_SAMPLE values (?1, 1, 1, 30, ?2, 1, ?3, 0, 0, 0, 0)",
            (T0 + m * 60, steps, hr),
        )?;
    }
    for d in 0..3i64 {
        let ms = (T0 + d * 86_400) * 1000;
        db.execute(
            "insert into HUAMI_HEART_RATE_RESTING_SAMPLE values (?1, 1, 60, ?2)",
            (ms, 54 + d),
        )?;
        db.execute("insert into HUAMI_SPO2_SAMPLE values (?1, 1, 0, 97)", (ms + 3_600_000,))?;
        db.execute("insert into HUAMI_SPO2_SAMPLE values (?1, 1, 0, 0)", (ms + 7_200_000,))?;
        db.execute(
            "insert into HUAMI_SLEEP_RESPIRATORY_RATE_SAMPLE values (?1, 1, 60, 14)",
            (ms + 1_800_000,),
        )?;
        db.execute(
            "insert into MI_SCALE_WEIGHT_SAMPLE values (?1, 2, 1, 71.4)",
            (ms + 25_200_000,),
        )?;
        db.execute(
            "insert into XIAOMI_SLEEP_STAGE_SAMPLE values (?1, 1, 2)",
            (ms + 600_000,),
        )?;
    }
    Ok(())
}

async fn upload(env: &Env, bytes: Vec<u8>, slug: &str) -> anyhow::Result<Option<i64>> {
    let sha = env
        .blobs
        .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(env.fam.profile(slug)), &bytes)?;
    let mut c = env.db.pool.acquire().await?;
    let payload = json!({
        "profile_id": env.fam.profile(slug).to_string(),
        "household_id": env.fam.household_id.to_string(),
        "blob_sha256": sha,
        "filename": "Gadgetbridge",
    });
    Ok(jobs::enqueue(&mut c, gadgetbridge::JOB, &payload, EnqueueOptions::default()).await?)
}

async fn job(env: &Env, id: Option<i64>) -> anyhow::Result<(String, Value, Option<String>)> {
    jobs::drain(&env.ctx, "core", 5, None).await?;
    Ok(
        sqlx::query_as("select state, coalesce(result, 'null'::jsonb), last_error from job where id = $1")
            .bind(id)
            .fetch_one(&env.db.pool)
            .await?,
    )
}

#[tokio::test]
async fn a_gadgetbridge_database_imports_its_device_tables() -> R {
    let env = Env::new().await?;
    let sam = env.fam.profile("sam");
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Gadgetbridge");
    build(&path)?;
    // the export as the app leaves it: the main file, with the WAL checkpointed into it
    let bytes = std::fs::read(&path)?;
    assert_eq!(&bytes[..16], b"SQLite format 3\0");
    assert_eq!(
        ownhealth_core::documents::sniff("Gadgetbridge", &bytes[..64], None),
        "gadgetbridge_db"
    );

    let (state, result, err) = job(&env, upload(&env, bytes.clone(), "sam").await?).await?;
    assert_eq!(state, "done", "{err:?}");
    let by_metric: Vec<(String, i64)> =
        sqlx::query_as("select metric, count(*) from wearable_sample where profile_id = $1 group by 1 order by 1")
            .bind(sam)
            .fetch_all(&env.db.pool)
            .await?;
    assert_eq!(
        by_metric,
        vec![
            ("hr".into(), 1440 - 2 * 15),
            ("hr_resting".into(), 3),
            ("resp_rate".into(), 3),
            ("spo2".into(), 3),
            ("steps".into(), 600),
            ("weight".into(), 3),
        ]
    );
    assert_eq!(result["accepted"], json!(1440 - 30 + 3 + 3 + 3 + 600 + 3));
    // seconds and milliseconds both land on the right instant
    let first_steps: chrono::DateTime<Utc> =
        sqlx::query_scalar("select min(t) from wearable_sample where profile_id = $1 and metric = 'steps'")
            .bind(sam)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(
        first_steps,
        Utc.timestamp_opt(T0 + 480 * 60, 0).single().unwrap_or_default()
    );
    let weight_at: chrono::DateTime<Utc> =
        sqlx::query_scalar("select min(t) from wearable_sample where profile_id = $1 and metric = 'weight'")
            .bind(sam)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(
        weight_at,
        Utc.timestamp_opt(T0 + 25_200, 0).single().unwrap_or_default()
    );
    // a table that records the phone's offset keeps it; the others keep none
    let offsets: Vec<(String, Option<i16>)> =
        sqlx::query_as("select distinct metric, tz_offset_min from wearable_sample where profile_id = $1 order by 1")
            .bind(sam)
            .fetch_all(&env.db.pool)
            .await?;
    assert_eq!(
        offsets,
        vec![
            ("hr".into(), None),
            ("hr_resting".into(), Some(60)),
            ("resp_rate".into(), Some(60)),
            ("spo2".into(), None),
            ("steps".into(), None),
            ("weight".into(), None),
        ]
    );
    // one wearable source per device, named by its alias, keyed by its identifier
    let devices: Vec<(String, Option<String>, Option<String>)> =
        sqlx::query_as("select provider, device, external_id from wearable_source where profile_id = $1 order by id")
            .bind(sam)
            .fetch_all(&env.db.pool)
            .await?;
    assert_eq!(
        devices,
        vec![
            (
                "gadgetbridge".into(),
                Some("Pulsera de Sam".into()),
                Some("C8:0F:10:00:00:01".into())
            ),
            (
                "gadgetbridge".into(),
                Some("Mi Smart Scale 2".into()),
                Some("C8:0F:10:00:00:02".into())
            ),
        ]
    );
    // the document owns the samples and says what it did not import
    let (doc, flags): (uuid::Uuid, Value) =
        sqlx::query_as("select id, flags from document where profile_id = $1 and mime = 'application/vnd.sqlite3'")
            .bind(sam)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(flags["gadgetbridge"]["user_check_passed"], true);
    // sleep stages are listed, not guessed; an empty table is not listed
    assert_eq!(
        flags["gadgetbridge"]["not_imported"],
        json!({"XIAOMI_SLEEP_STAGE_SAMPLE": 3})
    );
    let owned = env
        .count(
            "select count(*) from wearable_sample where profile_id = $1 and document_id is not null",
            sam,
        )
        .await?;
    let all = env
        .count("select count(*) from wearable_sample where profile_id = $1", sam)
        .await?;
    assert_eq!(owned, all);
    let days = env
        .count(
            "select count(*) from wearable_rollup where profile_id = $1 and metric = 'steps' and bucket = 'day'",
            sam,
        )
        .await?;
    assert!(days >= 1);

    // the same file again: the same document, nothing new
    let (state, again, _) = job(&env, upload(&env, bytes, "sam").await?).await?;
    assert_eq!(state, "done");
    assert_eq!(again["document_id"], json!(doc.to_string()), "{again}");
    assert_eq!(
        env.count("select count(*) from wearable_sample where profile_id = $1", sam)
            .await?,
        all
    );
    Ok(())
}

#[tokio::test]
async fn another_sqlite_file_fails_for_good_and_writes_nothing() -> R {
    let env = Env::new().await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.db");
    Connection::open(&path)?
        .execute_batch("create table notes (id integer primary key, body text); insert into notes values (1, 'x');")?;
    let (state, _, err) = job(&env, upload(&env, std::fs::read(&path)?, "sam").await?).await?;
    assert_eq!(state, "dead");
    assert!(err.unwrap_or_default().contains("not a Gadgetbridge database"));
    let mut garbage = b"SQLite format 3\0".to_vec();
    garbage.extend(std::iter::repeat_n(0u8, 4096));
    let (state, _, _) = job(&env, upload(&env, garbage, "sam").await?).await?;
    assert_eq!(state, "dead");
    assert_eq!(
        env.count(
            "select count(*) from wearable_sample where profile_id = $1",
            env.fam.profile("sam")
        )
        .await?,
        0
    );
    Ok(())
}

/// A small export: one band with one resting heart rate per day for `days` days from `SMALL_T0`, plus
/// rows at the given raw TIMESTAMP values (milliseconds).
const SMALL_T0: i64 = T0 - 100 * 86_400; // 2026-07-18, so 59 days stay in the past

fn small(path: &Path, days: i64, odd: &[i64]) -> rusqlite::Result<Vec<u8>> {
    let db = Connection::open(path)?;
    db.execute_batch(
        "create table DEVICE (_id integer primary key, NAME text not null, IDENTIFIER text not null unique);
         insert into DEVICE values (1, 'Amazfit Band 7', 'C8:0F:10:00:00:01');
         create table HUAMI_HEART_RATE_RESTING_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           HEART_RATE integer not null, primary key (TIMESTAMP, DEVICE_ID));",
    )?;
    for d in 0..days {
        db.execute(
            "insert into HUAMI_HEART_RATE_RESTING_SAMPLE values (?1, 1, ?2)",
            ((SMALL_T0 + d * 86_400) * 1000, 50 + d % 10),
        )?;
    }
    for ms in odd {
        db.execute("insert into HUAMI_HEART_RATE_RESTING_SAMPLE values (?1, 1, 60)", (*ms,))?;
    }
    drop(db);
    std::fs::read(path).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

#[tokio::test]
async fn timestamps_outside_any_real_reading_are_bad_times_not_samples() -> R {
    let env = Env::new().await?;
    let sam = env.fam.profile("sam");
    let dir = tempfile::tempdir()?;
    // 1970-01-01 (an unset clock), 1999, and ten years ahead
    let future = (Utc::now() + chrono::Duration::days(3650)).timestamp_millis();
    let bytes = small(&dir.path().join("gb"), 3, &[0, 915_148_800_000, future])?;
    let (state, result, err) = job(&env, upload(&env, bytes, "sam").await?).await?;
    assert_eq!(state, "done", "{err:?}");
    assert_eq!(result["reasons"], json!({"bad_time": 3}), "{result}");
    assert_eq!(result["accepted"], json!(3));
    let (lo, hi): (chrono::DateTime<Utc>, chrono::DateTime<Utc>) =
        sqlx::query_as("select min(t), max(t) from wearable_sample where profile_id = $1")
            .bind(sam)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(lo, Utc.timestamp_opt(SMALL_T0, 0).single().unwrap_or_default());
    assert_eq!(
        hi,
        Utc.timestamp_opt(SMALL_T0 + 2 * 86_400, 0).single().unwrap_or_default()
    );
    Ok(())
}

#[tokio::test]
async fn removing_an_older_cumulative_export_keeps_what_the_newer_one_holds() -> R {
    let env = Env::new().await?;
    let sam = env.fam.profile("sam");
    let dir = tempfile::tempdir()?;
    // January's export, then February's, which holds January again (Gadgetbridge exports everything)
    let jan = small(&dir.path().join("jan"), 31, &[])?;
    let feb = small(&dir.path().join("feb"), 59, &[])?;
    let (state, _, err) = job(&env, upload(&env, jan, "sam").await?).await?;
    assert_eq!(state, "done", "{err:?}");
    let (state, _, err) = job(&env, upload(&env, feb, "sam").await?).await?;
    assert_eq!(state, "done", "{err:?}");
    let docs: Vec<uuid::Uuid> = sqlx::query_scalar(
        "select id from document where profile_id = $1 and mime = 'application/vnd.sqlite3' order by created_at",
    )
    .bind(sam)
    .fetch_all(&env.db.pool)
    .await?;
    assert_eq!(docs.len(), 2);
    let mut c = env.db.pool.acquire().await?;
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut c, docs[0], "tidy up").await?;
    let left = env
        .count("select count(*) from wearable_sample where profile_id = $1", sam)
        .await?;
    assert_eq!(left, 59, "February's export still holds every day");
    let days = env
        .count(
            "select count(*) from wearable_rollup where profile_id = $1 and metric = 'hr_resting' and bucket = 'day'",
            sam,
        )
        .await?;
    assert_eq!(days, 59);
    Ok(())
}

#[tokio::test]
async fn removing_the_newest_export_gives_the_older_one_its_samples_back() -> R {
    let env = Env::new().await?;
    let sam = env.fam.profile("sam");
    let dir = tempfile::tempdir()?;
    let jan = small(&dir.path().join("jan"), 31, &[])?;
    let feb = small(&dir.path().join("feb"), 59, &[])?;
    let (state, _, err) = job(&env, upload(&env, jan, "sam").await?).await?;
    assert_eq!(state, "done", "{err:?}");
    let (state, _, err) = job(&env, upload(&env, feb, "sam").await?).await?;
    assert_eq!(state, "done", "{err:?}");
    let docs: Vec<uuid::Uuid> = sqlx::query_scalar(
        "select id from document where profile_id = $1 and mime = 'application/vnd.sqlite3' order by created_at",
    )
    .bind(sam)
    .fetch_all(&env.db.pool)
    .await?;
    let mut c = env.db.pool.acquire().await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(docs[1])
        .execute(&mut *c)
        .await?;
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut c, docs[1], "wrong export").await?;
    drop(c);
    jobs::drain(&env.ctx, "core", 5, None).await?;
    let left = env
        .count("select count(*) from wearable_sample where profile_id = $1", sam)
        .await?;
    assert_eq!(left, 31, "January's export still holds its days");
    let days = env
        .count(
            "select count(*) from wearable_rollup where profile_id = $1 and metric = 'hr_resting' and bucket = 'day'",
            sam,
        )
        .await?;
    assert_eq!(days, 31);
    Ok(())
}

#[tokio::test]
async fn an_export_deleted_before_its_queued_import_again_stays_deleted() -> R {
    let env = Env::new().await?;
    let sam = env.fam.profile("sam");
    let dir = tempfile::tempdir()?;
    for (name, days) in [("jan", 31), ("feb", 59)] {
        let (state, _, err) = job(
            &env,
            upload(&env, small(&dir.path().join(name), days, &[])?, "sam").await?,
        )
        .await?;
        assert_eq!(state, "done", "{err:?}");
    }
    let docs: Vec<uuid::Uuid> = sqlx::query_scalar(
        "select id from document where profile_id = $1 and mime = 'application/vnd.sqlite3' order by created_at",
    )
    .bind(sam)
    .fetch_all(&env.db.pool)
    .await?;
    let mut c = env.db.pool.acquire().await?;
    // both deleted, the newest while its import again is still queued
    for d in [docs[1], docs[0]] {
        sqlx::query("update document set status = 'retracted' where id = $1")
            .bind(d)
            .execute(&mut *c)
            .await?;
        ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut c, d, "tidy up").await?;
    }
    drop(c);
    jobs::drain(&env.ctx, "core", 5, None).await?;
    let left = env
        .count("select count(*) from wearable_sample where profile_id = $1", sam)
        .await?;
    assert_eq!(left, 0, "a deleted export brings nothing back");
    Ok(())
}

/// Two people sharing one scale, or using separate devices. Even the older rows without a user
/// column are ambiguous. A retry must not create samples, means or device links for either person.
#[tokio::test]
async fn a_database_naming_two_people_keeps_their_readings_out_of_one_profile() -> R {
    let env = Env::new().await?;
    let sam = env.fam.profile("sam");
    let dir = tempfile::tempdir()?;
    for device in [2, 3] {
        let path = dir.path().join(format!("Gadgetbridge-{device}"));
        build(&path)?;
        {
            let db = Connection::open(&path)?;
            if device == 3 {
                db.execute_batch("insert into DEVICE values (3, 'Scale', 'Test', 'third', 0, 'SCALE', null, null)")?;
            }
            db.execute(
                "insert into MI_SCALE_WEIGHT_SAMPLE values (?1, ?2, 2, 90.0)",
                (T0 * 1000 + 25_260_000, device),
            )?;
        }
        let bytes = std::fs::read(&path)?;
        for _ in 0..2 {
            let (state, result, err) = job(&env, upload(&env, bytes.clone(), "sam").await?).await?;
            assert_eq!(state, "done", "{err:?}");
            assert_eq!(result["accepted"], 0, "{result}");
            let left_out = (1440 - 30) + 600 + 3 + 3 + 3 + 3 + 1;
            assert_eq!(result["reasons"]["several_people"], json!(left_out), "{result}");
            for table in ["wearable_sample", "wearable_rollup", "wearable_source"] {
                let sql = format!("select count(*) from {table} where profile_id = $1");
                assert_eq!(env.count(&sql, sam).await?, 0, "{table}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_unsupported_sample_table_can_identify_a_second_person() -> R {
    let env = Env::new().await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("mixed");
    build(&path)?;
    Connection::open(&path)?.execute_batch(
        "alter table HUAMI_STRESS_SAMPLE add column USER_ID integer;
         insert into HUAMI_STRESS_SAMPLE values (1793000000, 1, 0, 70, 2);",
    )?;
    let (state, result, err) = job(&env, upload(&env, std::fs::read(path)?, "sam").await?).await?;
    assert_eq!(state, "done", "{err:?}");
    assert_eq!(result["accepted"], 0, "{result}");
    assert!(result["reasons"]["several_people"].as_i64().unwrap_or_default() > 0);
    for table in ["wearable_sample", "wearable_rollup", "wearable_source"] {
        let sql = format!("select count(*) from {table} where profile_id = $1");
        assert_eq!(env.count(&sql, env.fam.profile("sam")).await?, 0, "{table}");
    }
    Ok(())
}

#[tokio::test]
async fn a_mixed_legacy_export_cannot_keep_advertising_recovery_after_replay() -> R {
    let env = Env::new().await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("legacy");
    build(&path)?;
    Connection::open(&path)?.execute_batch("update MI_SCALE_WEIGHT_SAMPLE set USER_ID = 2")?;
    let (state, result, err) = job(&env, upload(&env, std::fs::read(path)?, "sam").await?).await?;
    assert_eq!(state, "done", "{err:?}");
    let id: uuid::Uuid = result["document_id"].as_str().expect("document").parse()?;
    // Reproduce the retained metadata after a retraction has cleared the old summary.
    sqlx::query("update document set flags = (flags - 'import') || jsonb_build_object('gadgetbridge', jsonb_build_object('samples', 3)) where id = $1")
        .bind(id).execute(&env.db.pool).await?;
    let mut c = env.db.pool.acquire().await?;
    let replay = gadgetbridge::import_gadgetbridge(&mut c, &env.blobs, id, None).await?;
    assert_eq!(replay.accepted, 0);
    assert!(replay.reasons.contains_key("several_people"));
    let eligible: bool = sqlx::query_scalar("select flags ? 'gadgetbridge' from document where id = $1")
        .bind(id)
        .fetch_one(&mut *c)
        .await?;
    assert!(!eligible, "a mixed file cannot restore shared readings");
    Ok(())
}

#[test]
fn a_utc_offset_reads_in_minutes_seconds_or_milliseconds() {
    use gadgetbridge::offset_minutes;
    assert_eq!(offset_minutes(60), Some(60));
    assert_eq!(offset_minutes(-300), Some(-300));
    assert_eq!(offset_minutes(3_600), Some(60));
    assert_eq!(offset_minutes(19_800), Some(330));
    assert_eq!(offset_minutes(7_200_000), Some(120));
    assert_eq!(offset_minutes(-18_000_000), Some(-300));
    assert_eq!(offset_minutes(0), Some(0));
    // not a quarter hour, or past ±14 h in every unit: no offset
    assert_eq!(offset_minutes(7), None);
    assert_eq!(offset_minutes(1_000), None);
    assert_eq!(offset_minutes(90_000_000), None);
}
