//! The way back for a device export whose second reading failed (#686): the same file, uploaded again. One export of
//! each kind that a retraction reads again. Synthetic files only.

mod common;

use common::{Env, R};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::documents::{REIMPORTED_EXPORTS, job_kind, owed_readings};
use ownhealth_core::jobs::{self, EnqueueOptions};
use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
use serde_json::{Value, json};
use uuid::Uuid;

/// A Gadgetbridge database of one band with one resting heart rate, on 2026-10-26.
fn gadgetbridge() -> anyhow::Result<Vec<u8>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("Gadgetbridge");
    let db = rusqlite::Connection::open(&file)?;
    db.execute_batch(
        "create table DEVICE (_id integer primary key, NAME text not null, IDENTIFIER text not null unique);
         insert into DEVICE values (1, 'Amazfit Band 7', 'C8:0F:10:00:00:01');
         create table HUAMI_HEART_RATE_RESTING_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           HEART_RATE integer not null, primary key (TIMESTAMP, DEVICE_ID));
         insert into HUAMI_HEART_RATE_RESTING_SAMPLE values (1793000000000, 1, 54);",
    )?;
    drop(db);
    Ok(std::fs::read(&file)?)
}

/// An Apple Health export of two days, with Lucía's birth date.
fn apple_health() -> anyhow::Result<Vec<u8>> {
    let mut zip = std::io::Cursor::new(Vec::new());
    write_export_to(
        &mut zip,
        &ExportSpec {
            days: 2,
            birth_date: chrono::NaiveDate::from_ymd_opt(2017, 6, 21).unwrap_or_default(),
            ..ExportSpec::default()
        },
    )?;
    Ok(zip.into_inner())
}

fn export(kind: &str) -> anyhow::Result<Vec<u8>> {
    Ok(match kind {
        "apple_health_zip" => apple_health()?,
        "gadgetbridge_db" => gadgetbridge()?,
        "libreview_csv" => include_bytes!("../../../../fixtures/cgm/libreview-en-mgdl.csv").to_vec(),
        "garmin_zip" => include_bytes!("../../../../fixtures/garmin/lucia-history.zip").to_vec(),
        "strava_zip" => include_bytes!("../../../../fixtures/strava/lucia-history.zip").to_vec(),
        "fitbit_takeout" => include_bytes!("../../../../fixtures/fitbit/legacy.zip").to_vec(),
        other => anyhow::bail!("{other}: no export for it here, add one"),
    })
}

/// Lucía's upload of `bytes`, imported; its document.
async fn upload(env: &Env, import: &str, bytes: &[u8]) -> anyhow::Result<Uuid> {
    let lucia = env.fam.profile("lucia");
    let payload = json!({
        "profile_id": lucia.to_string(),
        "household_id": env.fam.household_id.to_string(),
        "blob_sha256": env.blobs.put_bytes(BlobOwner::Profile(lucia), bytes)?,
        "filename": "export",
    });
    let mut c = env.db.pool.acquire().await?;
    let id = jobs::enqueue(&mut c, import, &payload, EnqueueOptions::default()).await?;
    drop(c);
    jobs::drain(&env.ctx, "core", 50, None).await?;
    let (state, result, error): (String, Option<Value>, Option<String>) =
        sqlx::query_as("select state, result, last_error from job where id = $1")
            .bind(id)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(state, "done", "{import}: {error:?}");
    let doc = result.as_ref().and_then(|r| r["document_id"].as_str());
    Ok(doc.expect("document").parse()?)
}

/// What the reading of `doc` still owes, and how many readings it holds.
async fn state(env: &Env, doc: Uuid) -> anyhow::Result<(Option<&'static str>, i64)> {
    let mut c = env.db.pool.acquire().await?;
    let owed = owed_readings(&mut c, &[doc]).await?.get(&doc).copied();
    let held = sqlx::query_scalar("select count(*) from wearable_sample where document_id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    Ok((owed, held))
}

/// Gives the reading of `doc` its only attempt, and the worker fails it before it read anything.
async fn second_reading_dies(env: &Env, import: &str, doc: Uuid) -> R {
    let mut c = env.db.pool.acquire().await?;
    let payload = json!({"document_id": doc.to_string()});
    jobs::enqueue(&mut c, import, &payload, EnqueueOptions::default()).await?;
    drop(c);
    assert_eq!(state(env, doc).await?, (Some("queued"), 0), "{import}, before it runs");
    let job = jobs::claim(&env.db.pool, "core", &env.ctx.worker_id, Some(&[import.to_string()])).await?;
    let job = job.expect("claimed import");
    assert_eq!(state(env, doc).await?, (Some("queued"), 0), "{import}, while it runs");
    let lost = jobs::JobError::permanent("the file could not be read");
    jobs::fail(&env.db.pool, &job, &lost, &env.ctx.worker_id).await?;
    Ok(())
}

#[tokio::test]
async fn the_same_file_uploaded_again_brings_back_what_a_failed_second_reading_left_out() -> R {
    for (kind, _) in REIMPORTED_EXPORTS {
        let env = Env::new().await?;
        let import = job_kind(kind).expect("import job");
        let bytes = export(kind)?;
        let doc = upload(&env, import, &bytes).await?;
        let (owed, held) = state(&env, doc).await?;
        assert_eq!(owed, None, "{kind}: imported");
        assert!(held > 0, "{kind}: the first import stored nothing");
        // as the retraction of another export leaves it when that one held the same readings
        sqlx::query("update document set flags = flags - 'import' where id = $1")
            .bind(doc)
            .execute(&env.db.pool)
            .await?;
        sqlx::query("delete from wearable_sample where document_id = $1")
            .bind(doc)
            .execute(&env.db.pool)
            .await?;
        second_reading_dies(&env, import, doc).await?;
        assert_eq!(state(&env, doc).await?, (Some("failed"), 0), "{kind}: it died");
        assert_eq!(upload(&env, import, &bytes).await?, doc, "{kind}: the same document");
        assert_eq!(state(&env, doc).await?, (None, held), "{kind}: uploaded again");
    }
    Ok(())
}
