//! The ways back for a device export whose second reading failed (#686): the same file uploaded again, or the
//! retraction of one more export. One export of each kind that a retraction reads again. Synthetic files only.

mod common;

use common::{Env, R};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::documents::{
    NewDocument, REIMPORTED_EXPORTS, create_document, job_kind, owed_readings, stored_mime,
};
use ownhealth_core::jobs::{self, EnqueueOptions};
use ownhealth_devices::store::{self, Conflict, Sample};
use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
use ownhealth_ingest_structured::retract::{reimport_kind, retract_document_facts_as_system};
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

/// One more active document of `slug`'s with the type of a stored `kind`, and these flags.
async fn document(env: &Env, slug: &str, kind: &str, bytes: &[u8], flags: Value) -> anyhow::Result<Uuid> {
    let owner = env.fam.profile(slug);
    let sha = env.blobs.put_bytes(BlobOwner::Profile(owner), bytes)?;
    let mime = stored_mime(kind).expect("stored type");
    let mut c = env.db.pool.acquire().await?;
    let new = NewDocument::upload(env.fam.household_id, Some(owner), &sha, mime, bytes.len() as i64);
    let id = create_document(&mut c, &new).await?.id;
    sqlx::query("update document set flags = $2 where id = $1")
        .bind(id)
        .bind(flags)
        .execute(&mut *c)
        .await?;
    Ok(id)
}

async fn retract(env: &Env, doc: Uuid) -> R {
    let mut tx = env.db.pool.begin().await?;
    retract_document_facts_as_system(&mut tx, doc, "test").await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Another export took the readings that an export of `kind` also holds, and the second reading of that one failed.
/// The retraction of the other export reads it again.
async fn a_further_retraction_reads_a_failed_export_again(kind: &str) -> R {
    let env = Env::new().await?;
    let import = job_kind(kind).expect("import job");
    let (_, flag) = REIMPORTED_EXPORTS.into_iter().find(|(k, _)| *k == kind).expect("flag");
    let doc = upload(&env, import, &export(kind)?).await?;
    let (_, held) = state(&env, doc).await?;
    assert!(held > 0, "{kind}: the first import stored nothing");
    let other = document(&env, "lucia", kind, b"another export", json!({flag: {}, "import": {}})).await?;
    sqlx::query("update wearable_sample set document_id = $2 where document_id = $1")
        .bind(doc)
        .bind(other)
        .execute(&env.db.pool)
        .await?;
    sqlx::query("update document set flags = flags - 'import' where id = $1")
        .bind(doc)
        .execute(&env.db.pool)
        .await?;
    second_reading_dies(&env, import, doc).await?;
    assert_eq!(state(&env, doc).await?, (Some("failed"), 0), "{kind}: it died");

    retract(&env, other).await?;
    assert_eq!(state(&env, doc).await?, (Some("queued"), 0), "{kind}: queued again");
    jobs::drain(&env.ctx, "core", 50, None).await?;
    assert_eq!(state(&env, doc).await?, (None, held), "{kind}: read again");
    Ok(())
}

#[tokio::test]
async fn a_further_retraction_reads_a_failed_gadgetbridge_export_again() -> R {
    a_further_retraction_reads_a_failed_export_again("gadgetbridge_db").await
}

#[tokio::test]
async fn a_further_retraction_reads_a_failed_garmin_export_again() -> R {
    a_further_retraction_reads_a_failed_export_again("garmin_zip").await
}

#[tokio::test]
async fn a_further_retraction_reads_a_failed_strava_export_again() -> R {
    a_further_retraction_reads_a_failed_export_again("strava_zip").await
}

#[tokio::test]
async fn a_further_retraction_reads_a_failed_fitbit_export_again() -> R {
    a_further_retraction_reads_a_failed_export_again("fitbit_takeout").await
}

/// A file with the type of an export but without the export's own flag was never read as one. It gets no job and keeps
/// its mark, also when the caller names it among the peers.
#[tokio::test]
async fn a_file_that_was_never_an_export_is_not_read_again() -> R {
    let env = Env::new().await?;
    for (kind, flag) in REIMPORTED_EXPORTS {
        let export = document(
            &env,
            "lucia",
            kind,
            format!("{kind} {flag} 1").as_bytes(),
            json!({flag: {}, "import": {}}),
        )
        .await?;
        let failed = document(
            &env,
            "lucia",
            kind,
            format!("{kind} {flag} 2").as_bytes(),
            json!({flag: {}}),
        )
        .await?;
        let plain = document(&env, "lucia", kind, format!("{kind} {flag} 3").as_bytes(), json!({})).await?;
        let marked = document(
            &env,
            "lucia",
            kind,
            format!("{kind} {flag} 4").as_bytes(),
            json!({"import": {}}),
        )
        .await?;
        let mut c = env.db.pool.acquire().await?;
        reimport_kind(&mut c, export, kind, flag, &[failed, plain, marked].into()).await?;
        let queued: Vec<String> =
            sqlx::query_scalar("select payload->>'document_id' from job where payload->>'document_id' = any($1)")
                .bind([export, failed, plain, marked].map(|d| d.to_string()).to_vec())
                .fetch_all(&mut *c)
                .await?;
        assert_eq!(queued, [failed.to_string()], "{kind}: only the export is read again");
        let kept: bool = sqlx::query_scalar("select flags ? 'import' from document where id = $1")
            .bind(marked)
            .fetch_one(&mut *c)
            .await?;
        assert!(kept, "{kind}: the other file keeps its mark");
    }
    Ok(())
}

/// An export moves to Sam and waits for its reading there. Another export of Sam's is withdrawn before that, so a second
/// reading waits too. The first one brings the readings once, and the second one leaves them and the import mark alone.
#[tokio::test]
async fn a_moved_export_that_still_waits_is_read_once_after_a_retraction_there() -> R {
    for kind in ["gadgetbridge_db", "garmin_zip", "strava_zip", "fitbit_takeout"] {
        let env = Env::new().await?;
        let import = job_kind(kind).expect("import job");
        let (_, flag) = REIMPORTED_EXPORTS.into_iter().find(|(k, _)| *k == kind).expect("flag");
        let (sam, user) = (env.fam.profile("sam"), env.fam.user("alex"));
        let doc = upload(&env, import, &export(kind)?).await?;
        let (_, held) = state(&env, doc).await?;
        assert!(held > 0, "{kind}: the first import stored nothing");

        let other = document(&env, "sam", kind, b"another export", json!({flag: {}, "import": {}})).await?;
        let mut tx = env.db.pool.begin().await?;
        let source = store::device_source(&mut tx, sam, "fit", Some("Another watch"), None, None).await?;
        let reading = Sample {
            metric: "hr_resting",
            t: "2026-10-20T06:00:00Z".parse()?,
            t_end: None,
            v: 58.0,
            tz: None,
            source,
        };
        store::write(&mut tx, sam, Some(other), vec![reading], Conflict::Keep).await?;
        tx.commit().await?;

        let mut tx = env.db.pool.begin().await?;
        ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, sam, user, None).await?;
        tx.commit().await?;
        retract(&env, other).await?;
        assert_eq!(state(&env, doc).await?, (Some("queued"), 0), "{kind}: moved");

        let mut marks: Vec<Value> = Vec::new();
        for (runs, expected) in [["queued", "queued"], ["done", "queued"], ["done", "done"]]
            .into_iter()
            .enumerate()
        {
            if runs > 0 {
                jobs::drain(&env.ctx, "core", 1, Some(&[import.to_string()])).await?;
                assert_eq!(state(&env, doc).await?, (None, held), "{kind}: {runs} read");
                let mark = sqlx::query_scalar("select flags->'import' from document where id = $1 and profile_id = $2")
                    .bind(doc)
                    .bind(sam)
                    .fetch_one(&env.db.pool)
                    .await?;
                marks.push(mark);
            }
            let states: Vec<String> = sqlx::query_scalar(
                "select state from job where payload->>'document_id' = $1 and kind = $2 order by id",
            )
            .bind(doc.to_string())
            .bind(import)
            .fetch_all(&env.db.pool)
            .await?;
            assert_eq!(states, expected, "{kind}: {runs} read");
        }
        assert_eq!(marks[0]["accepted"], json!(held), "{kind}: {}", marks[0]);
        assert_eq!(marks[1], marks[0], "{kind}: the second reading changed the import mark");
        let all: i64 = sqlx::query_scalar("select count(*) from wearable_sample")
            .fetch_one(&env.db.pool)
            .await?;
        assert_eq!(all, held, "{kind}: on no other profile");
    }
    Ok(())
}
