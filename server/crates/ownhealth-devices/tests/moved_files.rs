//! A stored file that moves to another profile: its own import reads it there, and its readings come along. A file that
//! no import reads moves without a job, unless a saved reading names it. Synthetic files only.

mod common;
mod fit_writer;

use std::time::Duration;

use chrono::{DateTime, Utc};
use common::{Env, R};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::jobs::{self, EnqueueOptions, Job};
use ownhealth_core::lifecycle;
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_devices::{fit, gadgetbridge};
use serde_json::{Value, json};
use uuid::Uuid;

/// A band's database with a resting heart rate on 2026-10-26 and one on the next day.
fn band() -> anyhow::Result<Vec<u8>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("Gadgetbridge");
    let db = rusqlite::Connection::open(&file)?;
    db.execute_batch(
        "create table DEVICE (_id integer primary key, NAME text not null, IDENTIFIER text not null unique);
         insert into DEVICE values (1, 'Amazfit Band 7', 'C8:0F:10:00:00:01');
         create table HUAMI_HEART_RATE_RESTING_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           HEART_RATE integer not null, primary key (TIMESTAMP, DEVICE_ID));
         insert into HUAMI_HEART_RATE_RESTING_SAMPLE values (1793000000000, 1, 54), (1793086400000, 1, 55);",
    )?;
    drop(db);
    Ok(std::fs::read(&file)?)
}

fn files() -> anyhow::Result<Vec<(&'static str, &'static str, Vec<u8>)>> {
    Ok(vec![
        ("a FIT file", fit::JOB, fit_writer::ride()),
        ("a FIT file with a route", fit::JOB, fit_writer::run_with_gps()),
        ("a Gadgetbridge export", gadgetbridge::JOB, band()?),
    ])
}

/// What a reading says, apart from whose it is: metric, start, end, value, offset, and its device.
type Reading = (
    String,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    f32,
    Option<i16>,
    String,
    Option<String>,
    Option<String>,
);

async fn readings(env: &Env, slug: &str) -> anyhow::Result<Vec<Reading>> {
    Ok(sqlx::query_as(
        "select w.metric, w.t, w.t_end, w.v, w.tz_offset_min, s.provider, s.device, s.external_id \
         from wearable_sample w join wearable_source s on s.id = w.source_id and s.profile_id = w.profile_id \
         where w.profile_id = $1 order by w.metric, w.t",
    )
    .bind(env.fam.profile(slug))
    .fetch_all(&env.db.pool)
    .await?)
}

/// Lucía's import of `bytes`, done: its document.
async fn import(env: &Env, kind: &str, bytes: &[u8]) -> anyhow::Result<Uuid> {
    ownhealth_ingest_pdf::register();
    let lucia = env.fam.profile("lucia");
    let sha = env.blobs.put_bytes(BlobOwner::Profile(lucia), bytes)?;
    let payload = json!({
        "profile_id": lucia.to_string(),
        "household_id": env.fam.household_id.to_string(),
        "blob_sha256": sha,
        "filename": "upload",
        "channel": "folder",
    });
    let mut c = env.db.pool.acquire().await?;
    jobs::enqueue(&mut c, kind, &payload, EnqueueOptions::default()).await?;
    drop(c);
    drain(env).await?;
    Ok(sqlx::query_scalar("select id from document")
        .fetch_one(&env.db.pool)
        .await?)
}

/// Runs every import that waits, the PDF one included.
async fn drain(env: &Env) -> R {
    let kinds = [fit::JOB, gadgetbridge::JOB, "import.pdf"].map(String::from);
    jobs::drain(&env.ctx, "core", 10, Some(&kinds)).await?;
    Ok(())
}

async fn move_to(env: &Env, conn: &mut sqlx::PgConnection, doc: Uuid, slug: &str) -> anyhow::Result<Option<i64>> {
    let (to, user) = (env.fam.profile(slug), env.fam.user("alex"));
    Ok(ownhealth_ingest_pdf::assign_document_as_system(conn, &env.blobs, doc, to, user, None).await?)
}

async fn moved(env: &Env, doc: Uuid, slug: &str) -> anyhow::Result<Option<i64>> {
    let mut tx = env.db.pool.begin().await?;
    let job = move_to(env, &mut tx, doc, slug).await?;
    tx.commit().await?;
    Ok(job)
}

/// The document is still the only one, on `slug`, with its one arrival; nobody was asked to do anything about it, and
/// every import ended well.
async fn assert_settled(env: &Env, doc: Uuid, slug: &str, case: &str) -> R {
    let documents: Vec<(Uuid, Option<Uuid>, String)> = sqlx::query_as("select id, profile_id, status from document")
        .fetch_all(&env.db.pool)
        .await?;
    assert_eq!(
        documents,
        [(doc, Some(env.fam.profile(slug)), "active".to_string())],
        "{case}"
    );
    let arrivals: Vec<String> = sqlx::query_scalar("select channel from document_source")
        .fetch_all(&env.db.pool)
        .await?;
    assert_eq!(arrivals, ["folder"], "{case}");
    let items: Vec<String> = sqlx::query_scalar("select kind from review_item")
        .fetch_all(&env.db.pool)
        .await?;
    assert_eq!(items, Vec::<String>::new(), "{case}");
    let ended: Vec<String> = sqlx::query_scalar("select distinct state from job where kind like 'import.%'")
        .fetch_all(&env.db.pool)
        .await?;
    assert_eq!(ended, ["done"], "{case}");
    Ok(())
}

/// To Sam and back to Lucía: each time the readings are on the document's profile, the same as before, and on no other.
#[tokio::test]
async fn the_readings_of_a_moved_file_come_along() -> R {
    for (what, kind, bytes) in files()? {
        let env = Env::new().await?;
        let doc = import(&env, kind, &bytes).await?;
        let before = readings(&env, "lucia").await?;
        assert!(!before.is_empty(), "{what}");
        for (from, to) in [("lucia", "sam"), ("sam", "lucia")] {
            let case = format!("{what}, to {to}");
            let job = moved(&env, doc, to).await?;
            let queued: Option<String> = sqlx::query_scalar("select kind from job where id = $1")
                .bind(job)
                .fetch_optional(&env.db.pool)
                .await?;
            assert_eq!(queued.as_deref(), Some(kind), "{case}");
            assert!(readings(&env, from).await?.is_empty(), "{case}: left behind");
            drain(&env).await?;
            assert_eq!(readings(&env, to).await?, before, "{case}");
            assert!(readings(&env, from).await?.is_empty(), "{case}: on the old profile");
            assert_settled(&env, doc, to, &case).await?;
        }
    }
    Ok(())
}

/// Moved to Sam, with Sam's run given to this worker.
async fn sams_run(env: &Env, kind: &str, doc: Uuid) -> anyhow::Result<Job> {
    let queued = moved(env, doc, "sam").await?;
    let job = jobs::claim(&env.db.pool, "core", &env.ctx.worker_id, Some(&[kind.to_string()]))
        .await?
        .expect("claimed import");
    assert_eq!(Some(job.id), queued);
    Ok(job)
}

async fn finish(env: &Env, job: &Job, out: Option<&Value>) -> R {
    jobs::complete(&env.db.pool, job, &env.ctx.worker_id, out).await?;
    drain(env).await
}

/// The file goes back to Lucía before Sam's run starts: Sam's run reads nothing, and Lucía's own brings the readings.
#[tokio::test]
async fn a_run_for_a_profile_the_file_has_left_reads_nothing() -> R {
    for (what, kind, bytes) in files()? {
        let env = Env::new().await?;
        let doc = import(&env, kind, &bytes).await?;
        let before = readings(&env, "lucia").await?;
        let job = sams_run(&env, kind, doc).await?;
        moved(&env, doc, "lucia").await?;

        let run = jobs::handler_for(kind).expect("import handler");
        let out = run(env.ctx.clone(), job.clone()).await?;
        assert_eq!(
            out.as_ref().map(|o| &o["reasons"]),
            Some(&json!({"moved": 1})),
            "{what}"
        );
        for slug in ["lucia", "sam"] {
            assert!(readings(&env, slug).await?.is_empty(), "{what}: {slug}");
        }
        finish(&env, &job, out.as_ref()).await?;
        assert_eq!(readings(&env, "lucia").await?, before, "{what}");
        assert_settled(&env, doc, "lucia", what).await?;
    }
    Ok(())
}

/// The move back to Lucía is not committed yet when Sam's run starts: the run waits for it, and leaves nothing on Sam.
#[tokio::test]
async fn a_run_waits_for_a_move_that_takes_its_file_away() -> R {
    for (what, kind, bytes) in files()? {
        let env = Env::new().await?;
        let doc = import(&env, kind, &bytes).await?;
        let before = readings(&env, "lucia").await?;
        let job = sams_run(&env, kind, doc).await?;
        let mut back = env.db.pool.begin().await?;
        move_to(&env, &mut back, doc, "lucia").await?;

        let run = jobs::handler_for(kind).expect("import handler");
        let running = tokio::spawn(run(env.ctx.clone(), job.clone()));
        let mut waits = false;
        for _ in 0..200 {
            waits = sqlx::query_scalar(
                "select exists (select 1 from pg_locks l join pg_stat_activity a on a.pid = l.pid \
                 where not l.granted and a.datname = current_database())",
            )
            .fetch_one(&env.db.pool)
            .await?;
            if waits || running.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(waits, "{what}: the run did not wait for the move");
        back.commit().await?;

        let out = running.await??;
        finish(&env, &job, out.as_ref()).await?;
        let left = readings(&env, "sam").await?;
        assert!(left.is_empty(), "{what}: left on the profile it is not on");
        assert_eq!(readings(&env, "lucia").await?, before, "{what}");
        assert_settled(&env, doc, "lucia", what).await?;
    }
    Ok(())
}

/// Files that no import reads: an archive and its support file, an ECG that an Apple Health export brought, and a WebP
/// label photo.
fn unread_files() -> [(&'static str, &'static str, Value); 4] {
    [
        (
            ownhealth_core::archive::MIME,
            "other",
            json!({"archive_private": true, "clinical_archive": true}),
        ),
        (
            "application/octet-stream",
            "other",
            json!({"archive_private": true, "clinical_archive": false}),
        ),
        ("text/csv", "ecg", json!({"parent_document": Uuid::new_v4()})),
        ("image/webp", "other", json!({})),
    ]
}

/// One of them, stored on Lucía's profile: its document, its bytes and their hash.
async fn stored(env: &Env, mime: &str, doc_type: &str, flags: &Value) -> anyhow::Result<(Uuid, Vec<u8>, String)> {
    let lucia = env.fam.profile("lucia");
    let bytes = format!("a file of {mime}").into_bytes();
    let sha = env.blobs.put_bytes(BlobOwner::Profile(lucia), &bytes)?;
    let mut tx = env.db.pool.begin().await?;
    let file = NewDocument {
        doc_type: Some(doc_type),
        ..NewDocument::upload(env.fam.household_id, Some(lucia), &sha, mime, bytes.len() as i64)
    };
    let doc = create_document(&mut tx, &file).await?.id;
    sqlx::query("update document set flags = $2 where id = $1")
        .bind(doc)
        .bind(flags)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((doc, bytes, sha))
}

/// The file moves to Sam with no job, and opens there.
async fn assert_moves_without_a_job(env: &Env, (doc, bytes, sha): (Uuid, Vec<u8>, String), case: &str) -> R {
    assert_eq!(moved(env, doc, "sam").await?, None, "{case}");
    let imports: Vec<String> = sqlx::query_scalar("select kind from job where kind like 'import.%'")
        .fetch_all(&env.db.pool)
        .await?;
    assert_eq!(imports, Vec::<String>::new(), "{case}");
    let sam = BlobOwner::Profile(env.fam.profile("sam"));
    assert_eq!(env.blobs.get_bytes(sam, &sha)?, bytes, "{case}");
    Ok(())
}

#[tokio::test]
async fn a_file_that_no_import_reads_moves_without_a_job() -> R {
    let env = Env::new().await?;
    for (mime, doc_type, flags) in unread_files() {
        let file = stored(&env, mime, doc_type, &flags).await?;
        assert_moves_without_a_job(&env, file, mime).await?;
    }
    Ok(())
}

/// A person saved a reading from such a file (an agent proposed it, for example). The move would withdraw it and no
/// import would bring it back, so the move is refused and changes nothing. Once the reading is removed, the file moves.
#[tokio::test]
async fn a_file_that_no_import_reads_stays_while_a_saved_reading_names_it() -> R {
    // the reading's source names the file, or the reading itself does
    for by_source in [true, false] {
        let env = Env::new().await?;
        let lucia = env.fam.profile("lucia");
        for (mime, doc_type, flags) in unread_files() {
            let case = format!("{mime}, by source: {by_source}");
            let file = stored(&env, mime, doc_type, &flags).await?;
            let doc = file.0;
            let mut reading = ObservationIn::from_json(json!({
                "profile_id": lucia, "printed_name": "Hierro", "printed_value": "81", "printed_unit": "ug/dL",
                "value_num": "81", "alias_group": "iron", "unit_ucum": "ug/dL", "derivation_version": "test",
                "effective_at": "2026-09-14T08:00:00+00:00",
            }))?;
            reading.document_id = (!by_source).then_some(doc);
            let source = SrcIn {
                profile_id: Some(lucia),
                document_id: by_source.then_some(doc),
                ..SrcIn::new("agent_proposal")
            };
            let mut c = env.db.pool.acquire().await?;
            let options = CommitOptions::new("person");
            let saved = commit_observation(&mut c, &reading, &SrcRef::New(source), options)
                .await?
                .id;

            let refused = moved(&env, doc, "sam").await;
            let said = refused.as_ref().err().map(ToString::to_string).unwrap_or_default();
            assert!(said.contains("saved from this file"), "{case}: {refused:?}");
            let left: (Option<Uuid>, String) = sqlx::query_as(
                "select d.profile_id, o.status from document d, observation o where d.id = $1 and o.id = $2",
            )
            .bind(doc)
            .bind(saved)
            .fetch_one(&mut *c)
            .await?;
            assert_eq!(left, (Some(lucia), "current".to_string()), "{case}");

            lifecycle::retract(&mut c, "observation", saved, "read from the wrong file").await?;
            drop(c);
            assert_moves_without_a_job(&env, file, &case).await?;
        }
    }
    Ok(())
}
