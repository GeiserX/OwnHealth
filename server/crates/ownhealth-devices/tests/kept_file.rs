//! The file that an import stores beside the upload: a FIT file without its route, or the readings of an export ZIP.
//! It lands before the row that names it commits, so a hold keeps it until then, and removes it when the import ends
//! in any other way. Synthetic files only.

mod common;
mod fit_writer;

use std::io::{Cursor, Write};
use std::time::Duration;

use common::{Env, R};
use ownhealth_core::blobs::{BlobOwner, HOLD_JOB, REMOVE_UPLOAD_JOB, queue_removal};
use ownhealth_core::jobs::{self, EnqueueOptions, HandlerResult, Job};
use serde_json::{Value, json};
use zip::write::SimpleFileOptions;

const FIT: &str = "import.fit";

fn zip(members: &[(&str, &str)]) -> anyhow::Result<Vec<u8>> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in members {
        writer.start_file(*name, SimpleFileOptions::default())?;
        writer.write_all(text.as_bytes())?;
    }
    Ok(writer.finish()?.into_inner())
}

/// One upload of each kind that stores a second file.
fn uploads() -> anyhow::Result<Vec<(&'static str, Vec<u8>)>> {
    Ok(vec![
        (FIT, fit_writer::run_with_gps()),
        (
            "import.garmin_zip",
            zip(&[(
                "DI_CONNECT/DI-Connect-Aggregator/UDSFile_1.json",
                r#"[{"calendarDate":"2024-01-04","totalSteps":6200}]"#,
            )])?,
        ),
        (
            "import.strava_zip",
            zip(&[
                ("activities.csv", "File\nactivities/1.gpx\n"),
                (
                    "activities/1.gpx",
                    r#"<gpx xmlns="http://www.topografix.com/GPX/1/1"
 xmlns:gpxtpx="http://www.garmin.com/xmlschemas/TrackPointExtension/v1"><trk><type>running</type><trkseg>
 <trkpt lat="40.1" lon="-3.1"><time>2024-01-08T08:00:01Z</time>
 <extensions><gpxtpx:TrackPointExtension><gpxtpx:hr>120</gpxtpx:hr></gpxtpx:TrackPointExtension></extensions></trkpt>
 <trkpt lat="40.2" lon="-3.2"><time>2024-01-08T08:00:50Z</time>
 <extensions><gpxtpx:TrackPointExtension><gpxtpx:hr>140</gpxtpx:hr></gpxtpx:TrackPointExtension></extensions></trkpt>
 </trkseg></trk></gpx>"#,
                ),
            ])?,
        ),
        (
            "import.fitbit_takeout",
            zip(&[(
                "Takeout/Fitbit/Global Export Data/resting_heart_rate-2024-07-04.json",
                r#"[{"dateTime":"07/04/24 00:00:00","value":{"date":"07/04/24","value":55.4,"error":6.8}}]"#,
            )])?,
        ),
    ])
}

/// `who`'s upload of `bytes`, with its import given to this worker. Also answers the hash of the upload.
async fn upload(env: &Env, who: &str, kind: &str, bytes: &[u8]) -> anyhow::Result<(Job, String)> {
    let profile = env.fam.profile(who);
    let sha = env.blobs.put_bytes(BlobOwner::Profile(profile), bytes)?;
    let payload = json!({
        "profile_id": profile.to_string(),
        "household_id": env.fam.household_id.to_string(),
        "blob_sha256": sha,
        "filename": "upload.zip",
    });
    let mut c = env.db.pool.acquire().await?;
    let id = jobs::enqueue(&mut c, kind, &payload, EnqueueOptions::default()).await?;
    drop(c);
    let job = jobs::claim(&env.db.pool, "core", &env.ctx.worker_id, Some(&[kind.to_string()]))
        .await?
        .expect("claimed import");
    assert_eq!(Some(job.id), id);
    Ok((job, sha))
}

/// One run of `job` by a worker that stops before it reports how the run ended.
async fn run(env: &Env, job: &Job) -> HandlerResult {
    let import = jobs::handler_for(&job.kind).expect("import handler");
    import(env.ctx.clone(), job.clone()).await
}

/// The holds that wait: the file of each, and whether its time has come.
async fn holds(env: &Env) -> anyhow::Result<Vec<(String, bool)>> {
    Ok(sqlx::query_as(
        "select payload->>'blob_sha256', run_after <= now() from job where kind = $1 and state = 'queued' order by id",
    )
    .bind(HOLD_JOB)
    .fetch_all(&env.db.pool)
    .await?)
}

/// The time of every hold has come.
async fn end_the_hour(env: &Env) -> R {
    sqlx::query("update job set run_after = now() where kind = $1 and state = 'queued'")
        .bind(HOLD_JOB)
        .execute(&env.db.pool)
        .await?;
    Ok(())
}

/// Every hold and every removal that is due runs.
async fn clean_up(env: &Env) -> R {
    let kinds = [HOLD_JOB.to_string(), REMOVE_UPLOAD_JOB.to_string()];
    jobs::drain(&env.ctx, "core", 20, Some(&kinds)).await?;
    Ok(())
}

/// The stored file of every document of `who`.
async fn documents(env: &Env, who: &str) -> anyhow::Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where profile_id = $1 order by id")
            .bind(env.fam.profile(who))
            .fetch_all(&env.db.pool)
            .await?,
    )
}

fn stored(env: &Env, who: &str, sha: &str) -> bool {
    env.blobs.exists(BlobOwner::Profile(env.fam.profile(who)), sha)
}

/// The last write of an import, which marks its document as imported, runs `body` first.
async fn before_the_last_write(env: &Env, body: &str) -> R {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "create function last_write() returns trigger language plpgsql as $$ begin {body} return new; end $$; \
         create trigger last_write before update on document for each row \
         when (new.flags ? 'import') execute function last_write()"
    )))
    .execute(&env.db.pool)
    .await?;
    Ok(())
}

async fn the_last_write_works_again(env: &Env) -> R {
    sqlx::raw_sql("drop trigger last_write on document; drop function last_write()")
        .execute(&env.db.pool)
        .await?;
    Ok(())
}

/// Waits until `sql` answers true, for ten seconds at most.
async fn until(env: &Env, what: &str, sql: &str) -> R {
    for _ in 0..200 {
        let there: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .fetch_one(&env.db.pool)
            .await?;
        if there {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("{what}")
}

const SOMEBODY_WAITS: &str = "select exists (select 1 from pg_locks l join pg_stat_activity a on a.pid = l.pid \
                              where not l.granted and a.datname = current_database())";

/// The import fails after its second file landed. The file goes with the next clean-up and the upload stays, so the
/// next run saves the import, once, with its file.
#[tokio::test]
async fn a_failed_import_leaves_no_second_file() -> R {
    for (kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let (job, sent) = upload(&env, "lucia", kind, &bytes).await?;
        before_the_last_write(&env, "raise exception 'no more today';").await?;
        assert!(run(&env, &job).await.is_err(), "{kind}: the import did not fail");
        assert!(documents(&env, "lucia").await?.is_empty(), "{kind}");
        let held = holds(&env).await?;
        let [(kept, true)] = held.as_slice() else {
            panic!("{kind}: the clean-up of the second file is not due: {held:?}");
        };
        assert_ne!(kept, &sent, "{kind}");
        assert!(
            stored(&env, "lucia", kept),
            "{kind}: the failure came before the second file"
        );
        clean_up(&env).await?;
        assert!(!stored(&env, "lucia", kept), "{kind}: the second file stayed");
        assert!(stored(&env, "lucia", &sent), "{kind}: the upload went");

        the_last_write_works_again(&env).await?;
        run(&env, &job).await?;
        clean_up(&env).await?;
        assert_eq!(documents(&env, "lucia").await?, std::slice::from_ref(kept), "{kind}");
        assert!(stored(&env, "lucia", kept), "{kind}: the document lost its file");
        assert!(!stored(&env, "lucia", &sent), "{kind}: the upload stayed");
    }
    Ok(())
}

/// The worker stops after the second file landed and before the import committed. Nobody is left to clean up, so the
/// hold does it when its hour is over.
#[tokio::test]
async fn a_worker_that_stops_leaves_no_second_file() -> R {
    for (kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let (job, sent) = upload(&env, "lucia", kind, &bytes).await?;
        before_the_last_write(&env, "perform pg_advisory_xact_lock(4711);").await?;
        let mut gate = env.db.pool.acquire().await?;
        sqlx::query("select pg_advisory_lock(4711)").execute(&mut *gate).await?;
        let import = jobs::handler_for(kind).expect("import handler");
        let worker = tokio::spawn(import(env.ctx.clone(), job));
        until(&env, "the import never reached its last write", SOMEBODY_WAITS).await?;
        let held = holds(&env).await?;
        worker.abort();
        assert!(worker.await.is_err(), "{kind}: the worker ended before it was stopped");
        sqlx::query("select pg_advisory_unlock(4711)")
            .execute(&mut *gate)
            .await?;
        let [(kept, false)] = held.as_slice() else {
            panic!("{kind}: nothing outlives the worker to clean up: {held:?}");
        };
        assert!(stored(&env, "lucia", kept), "{kind}: the second file had not landed");

        // also waits until the database took the import back
        end_the_hour(&env).await?;
        clean_up(&env).await?;
        assert!(documents(&env, "lucia").await?.is_empty(), "{kind}");
        assert!(!stored(&env, "lucia", kept), "{kind}: the second file stayed");
        assert!(stored(&env, "lucia", &sent), "{kind}: the upload went");
    }
    Ok(())
}

/// The clean-up after a failed import asks who else uses the file: a document, another import or an inbox entry keeps
/// it. A document of another profile keeps its own copy only.
#[tokio::test]
async fn a_second_file_that_something_else_uses_stays() -> R {
    for (kind, bytes) in uploads()? {
        for user in ["a document", "another import", "an inbox entry", "another profile"] {
            let case = format!("{kind}, {user}");
            let env = Env::new().await?;
            let earlier = match user {
                "a document" => Some("lucia"),
                "another profile" => Some("sam"),
                _ => None,
            };
            if let Some(who) = earlier {
                let (first, _) = upload(&env, who, kind, &bytes).await?;
                run(&env, &first).await?;
                clean_up(&env).await?;
            }
            let (job, _) = upload(&env, "lucia", kind, &bytes).await?;
            before_the_last_write(&env, "raise exception 'no more today';").await?;
            assert!(run(&env, &job).await.is_err(), "{case}: the import did not fail");
            let held = holds(&env).await?;
            let [(kept, true)] = held.as_slice() else {
                panic!("{case}: the clean-up of the second file is not due: {held:?}");
            };
            let lucia = env.fam.profile("lucia");
            match user {
                "another import" => {
                    let payload = json!({
                        "profile_id": lucia.to_string(),
                        "household_id": env.fam.household_id.to_string(),
                        "blob_sha256": kept,
                    });
                    let mut c = env.db.pool.acquire().await?;
                    jobs::enqueue(&mut c, kind, &payload, EnqueueOptions::default()).await?;
                }
                "an inbox entry" => {
                    let inbox = env.source("folder", Some("lucia"), json!({}), None).await?;
                    sqlx::query(
                        "insert into source_item (source_id, profile_id, external_id, blob_sha256) \
                         values ($1, $2, 'x', decode($3, 'hex'))",
                    )
                    .bind(inbox.id)
                    .bind(lucia)
                    .bind(kept)
                    .execute(&env.db.pool)
                    .await?;
                }
                who => assert_eq!(
                    documents(&env, earlier.expect("an earlier import")).await?,
                    std::slice::from_ref(kept),
                    "{case}: {who} does not use the file"
                ),
            }
            clean_up(&env).await?;
            assert!(holds(&env).await?.is_empty(), "{case}: the clean-up did not run");
            assert_eq!(stored(&env, "lucia", kept), user != "another profile", "{case}");
            assert_eq!(stored(&env, "sam", kept), user == "another profile", "{case}");
        }
    }
    Ok(())
}

/// An import that is saved ends its hold in the same commit: nothing waits that could remove the file.
#[tokio::test]
async fn a_saved_import_ends_the_hold_of_its_file() -> R {
    for (kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let (job, _) = upload(&env, "lucia", kind, &bytes).await?;
        run(&env, &job).await?;
        let kept = documents(&env, "lucia").await?;
        assert_eq!(kept.len(), 1, "{kind}: {kept:?}");
        let ended: Vec<(String, String)> =
            sqlx::query_as("select payload->>'blob_sha256', state from job where kind = $1")
                .bind(HOLD_JOB)
                .fetch_all(&env.db.pool)
                .await?;
        assert_eq!(ended, [(kept[0].clone(), "done".to_string())], "{kind}");
        end_the_hour(&env).await?;
        clean_up(&env).await?;
        assert!(stored(&env, "lucia", &kept[0]), "{kind}: the document lost its file");
    }
    Ok(())
}

/// The import waits for the profile until its hold's hour is over and the hold has run. A file that landed now would
/// have nobody to remove it, so nothing lands, and the next run saves the import.
#[tokio::test]
async fn an_import_whose_hold_is_over_lands_nothing() -> R {
    for (kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let (job, _) = upload(&env, "lucia", kind, &bytes).await?;
        let mut other = env.db.pool.begin().await?;
        ownhealth_core::access::lock_profile_for_update(&mut other, env.fam.profile("lucia")).await?;
        let import = jobs::handler_for(kind).expect("import handler");
        let late = tokio::spawn(import(env.ctx.clone(), job.clone()));
        until(&env, "the import never waited for the profile", SOMEBODY_WAITS).await?;
        let held = holds(&env).await?;
        end_the_hour(&env).await?;
        clean_up(&env).await?;
        other.rollback().await?;
        let ended = late.await?;
        let [(kept, false)] = held.as_slice() else {
            panic!("{kind}: the import held no file while it waited: {held:?}");
        };
        let refused = ended.expect_err("the import landed a file without a hold");
        assert!(!refused.permanent, "{kind}: {}", refused.message);
        assert!(documents(&env, "lucia").await?.is_empty(), "{kind}");
        assert!(!stored(&env, "lucia", kept), "{kind}: a file landed after its hold");

        run(&env, &job).await?;
        clean_up(&env).await?;
        assert_eq!(documents(&env, "lucia").await?, std::slice::from_ref(kept), "{kind}");
        assert!(stored(&env, "lucia", kept), "{kind}: the document lost its file");
    }
    Ok(())
}

/// Another run saved the FIT import while this one waited. It gives the saved answer, and the clean-up of what it
/// stored leaves the document its file.
#[tokio::test]
async fn a_run_that_comes_second_leaves_the_document_its_file() -> R {
    let env = Env::new().await?;
    let bytes = fit_writer::run_with_gps();
    let (job, sent) = upload(&env, "lucia", FIT, &bytes).await?;
    let saved = run(&env, &job).await?.expect("import summary");
    let lucia = env.fam.profile("lucia");
    // as it was before the first run's commit: no answer, and the upload still there
    sqlx::query("update job set result = null, payload = payload - 'upload_released' where id = $1")
        .bind(job.id)
        .execute(&env.db.pool)
        .await?;
    env.blobs.put_bytes(BlobOwner::Profile(lucia), &bytes)?;
    let mut first = env.db.pool.begin().await?;
    ownhealth_core::access::lock_profile_for_update(&mut first, lucia).await?;
    let import = jobs::handler_for(FIT).expect("import handler");
    let second = tokio::spawn(import(env.ctx.clone(), job.clone()));
    until(&env, "the second run never waited for the first", SOMEBODY_WAITS).await?;
    sqlx::query("update job set result = $2 where id = $1")
        .bind(job.id)
        .bind(&saved)
        .execute(&mut *first)
        .await?;
    first.commit().await?;
    assert_eq!(second.await??, Some(saved));
    let kept = documents(&env, "lucia").await?;
    assert_eq!(kept.len(), 1, "{kept:?}");
    let held = holds(&env).await?;
    assert_eq!(
        held,
        [(kept[0].clone(), true)],
        "the second run's file is not cleaned up"
    );
    clean_up(&env).await?;
    assert!(holds(&env).await?.is_empty(), "the clean-up did not run");
    assert!(stored(&env, "lucia", &kept[0]), "the document lost its file");
    assert!(!stored(&env, "lucia", &sent), "the upload stayed");
    Ok(())
}

/// One run of `job` that must end although somebody holds a row it asks for, which `held` lets go of afterwards.
async fn run_beside(env: &Env, job: &Job, held: sqlx::Transaction<'_, sqlx::Postgres>) -> anyhow::Result<Value> {
    let ended = tokio::time::timeout(Duration::from_secs(10), run(env, job)).await;
    held.commit().await?;
    let Ok(ended) = ended else {
        panic!("{}: the import waited as long as the row was held", job.kind);
    };
    Ok(ended?.expect("import summary"))
}

/// A removal of the upload runs while the import ends: it asked who uses the file before the import let go of it, and
/// it holds its row. The import does not wait for it, and queues one more.
#[tokio::test]
async fn an_upload_goes_although_an_earlier_removal_is_held() -> R {
    for (kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let (job, sent) = upload(&env, "lucia", kind, &bytes).await?;
        let mut c = env.db.pool.acquire().await?;
        queue_removal(&mut c, env.fam.household_id, env.fam.profile("lucia"), &sent).await?;
        drop(c);
        let mut removal = env.db.pool.begin().await?;
        let rows = sqlx::query(
            "update job set dedupe_key = null, state = 'done', finished_at = now() \
             where kind = $1 and state = 'queued'",
        )
        .bind(REMOVE_UPLOAD_JOB)
        .execute(&mut *removal)
        .await?;
        assert_eq!(rows.rows_affected(), 1, "{kind}");
        run_beside(&env, &job, removal).await?;
        assert!(holds(&env).await?.is_empty(), "{kind}: the upload stays for an hour");
        clean_up(&env).await?;
        assert!(!stored(&env, "lucia", &sent), "{kind}: the upload stayed");
    }
    Ok(())
}

/// Somebody holds the job from before the end of its import until after it. The import is not saved: its second file
/// goes with the next clean-up and the upload stays. The next run saves it, and then the upload goes at once.
#[tokio::test]
async fn an_upload_goes_once_its_held_job_is_free() -> R {
    for (kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let (job, sent) = upload(&env, "lucia", kind, &bytes).await?;
        let mut holder = env.db.pool.begin().await?;
        sqlx::query("select id from job where id = $1 for update")
            .bind(job.id)
            .execute(&mut *holder)
            .await?;
        let ended = tokio::time::timeout(Duration::from_secs(10), run(&env, &job)).await;
        holder.commit().await?;
        let Ok(answer) = ended else {
            panic!("{kind}: the import waited as long as its job was held");
        };
        assert!(answer.is_err(), "{kind}: saved without its job");
        let held = holds(&env).await?;
        let [(kept, true)] = held.as_slice() else {
            panic!("{kind}: the second file is not cleaned up: {held:?}");
        };
        clean_up(&env).await?;
        assert!(!stored(&env, "lucia", kept), "{kind}: the second file stayed");
        assert!(stored(&env, "lucia", &sent), "{kind}: the refusal let the upload go");

        run(&env, &job).await?;
        assert!(holds(&env).await?.is_empty(), "{kind}: the upload stays for an hour");
        clean_up(&env).await?;
        assert!(!stored(&env, "lucia", &sent), "{kind}: the upload stayed");
        assert_eq!(documents(&env, "lucia").await?, std::slice::from_ref(kept), "{kind}");
        assert!(stored(&env, "lucia", kept), "{kind}: the document lost its file");
    }
    Ok(())
}

/// The removal cannot be queued, and the hour of the hold is over while the job still runs. The import let the upload
/// go in the commit that saved it, so the job no longer keeps the file.
#[tokio::test]
async fn a_job_that_still_runs_does_not_keep_the_upload_of_a_saved_import() -> R {
    for (kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let (job, sent) = upload(&env, "lucia", kind, &bytes).await?;
        sqlx::raw_sql(
            "create function no_removal() returns trigger language plpgsql as $$ begin \
             raise exception 'no removal now'; end $$; \
             create trigger no_removal before insert on job for each row \
             when (new.kind = 'blobs.remove_upload') execute function no_removal()",
        )
        .execute(&env.db.pool)
        .await?;
        run(&env, &job).await?;
        assert_eq!(
            holds(&env).await?,
            [(sent.clone(), false)],
            "{kind}: nothing is left to remove the upload"
        );
        end_the_hour(&env).await?;
        clean_up(&env).await?;
        let state: String = sqlx::query_scalar("select state from job where id = $1")
            .bind(job.id)
            .fetch_one(&env.db.pool)
            .await?;
        assert_eq!(state, "running", "{kind}");
        assert!(!stored(&env, "lucia", &sent), "{kind}: the upload stayed");
    }
    Ok(())
}

/// A later run of a saved import finds that the upload was let go already. It asks for no lock on its job, so the
/// removal is queued at once also while somebody holds that job.
#[tokio::test]
async fn a_later_run_does_not_ask_for_its_held_job() -> R {
    for (kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let (job, sent) = upload(&env, "lucia", kind, &bytes).await?;
        let saved = run(&env, &job).await?.expect("import summary");
        clean_up(&env).await?;
        env.blobs
            .put_bytes(BlobOwner::Profile(env.fam.profile("lucia")), &bytes)?;
        let mut holder = env.db.pool.begin().await?;
        sqlx::query("select id from job where id = $1 for update")
            .bind(job.id)
            .execute(&mut *holder)
            .await?;
        assert_eq!(run_beside(&env, &job, holder).await?, saved, "{kind}");
        assert!(holds(&env).await?.is_empty(), "{kind}: the upload stays for an hour");
        clean_up(&env).await?;
        assert!(!stored(&env, "lucia", &sent), "{kind}: the upload stayed");
    }
    Ok(())
}

/// Every ZIP import of [`uploads`] on its last attempt, stopped right after the commit that saved it: its job says that
/// the ZIP was let go, and no removal is queued yet. The lease is `expired`, or the worker reports a failure. Then the
/// job is done as it was saved, nobody is told of a failure, the ZIP goes, and the document keeps its file.
async fn stop_right_after_the_commit(expired: bool) -> R {
    for (kind, bytes) in uploads()?.into_iter().filter(|(kind, _)| *kind != FIT) {
        let env = Env::new().await?;
        let (mut job, sent) = upload(&env, "lucia", kind, &bytes).await?;
        sqlx::query("update job set max_attempts = attempts where id = $1")
            .bind(job.id)
            .execute(&env.db.pool)
            .await?;
        job.max_attempts = job.attempts;
        let answer = run(&env, &job).await?.expect("import summary");
        let queued = sqlx::query("delete from job where kind = $1 and state = 'queued'")
            .bind(REMOVE_UPLOAD_JOB)
            .execute(&env.db.pool)
            .await?;
        assert_eq!(queued.rows_affected(), 1, "{kind}: the removal of the ZIP");
        let let_go: bool = sqlx::query_scalar("select payload ? 'upload_released' from job where id = $1")
            .bind(job.id)
            .fetch_one(&env.db.pool)
            .await?;
        assert!(let_go, "{kind}: the job does not say that the ZIP was let go");

        if expired {
            sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
                .bind(job.id)
                .execute(&env.db.pool)
                .await?;
            assert_eq!(jobs::reap_expired(&env.db.pool).await?, 1, "{kind}");
        } else {
            let lost = jobs::JobError::retry("the connection was lost after the commit");
            let state = jobs::fail(&env.db.pool, &job, &lost, &env.ctx.worker_id).await?;
            assert_eq!(state, "done", "{kind}");
        }
        let ended: (String, Value, i64) = sqlx::query_as(
            "select state, result, (select count(*) from review_item where kind = 'job_failed') \
             from job where id = $1",
        )
        .bind(job.id)
        .fetch_one(&env.db.pool)
        .await?;
        assert_eq!(ended, ("done".to_string(), answer, 0), "{kind}");
        clean_up(&env).await?;
        assert!(!stored(&env, "lucia", &sent), "{kind}: the ZIP stayed");
        let kept = documents(&env, "lucia").await?;
        assert_eq!(kept.len(), 1, "{kind}: {kept:?}");
        assert!(stored(&env, "lucia", &kept[0]), "{kind}: the document lost its file");
    }
    Ok(())
}

/// The server stops right after the commit of a ZIP import, and the lease of its job runs out.
#[tokio::test]
async fn a_zip_goes_when_the_server_stops_right_after_the_commit() -> R {
    stop_right_after_the_commit(true).await
}

/// The worker reports a failure right after the commit of a ZIP import. The job in its hand is as it was claimed, so it
/// does not know that the ZIP was let go.
#[tokio::test]
async fn a_zip_goes_when_its_worker_fails_right_after_the_commit() -> R {
    stop_right_after_the_commit(false).await
}
