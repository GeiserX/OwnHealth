//! An upload whose import was saved, and whose worker stopped before the job was marked done: whatever runs the job
//! after that answers from what was saved. And the other way round: once somebody was told that an import failed, its
//! late worker saves nothing. Synthetic files only.

mod common;
mod fit_writer;

use std::time::Duration;

use common::{Env, R};
use ownhealth_core::blobs::{BlobOwner, HOLD_JOB, REMOVE_UPLOAD_JOB, sha256_of};
use ownhealth_core::documents::DROP_MOVED_JOB;
use ownhealth_core::jobs::{self, EnqueueOptions, HandlerResult, Job};
use ownhealth_core::review::{ReviewItemIn, create_item};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

/// One file of each kind, with a name for the messages.
fn uploads() -> anyhow::Result<Vec<(&'static str, &'static str, Vec<u8>)>> {
    let cgm = include_bytes!("../../../../fixtures/cgm/clarity-en-mgdl.csv");
    Ok(vec![
        ("a CGM export", ownhealth_devices::cgm_csv::JOB, cgm.to_vec()),
        (
            "a Gadgetbridge export",
            ownhealth_devices::gadgetbridge::JOB,
            gadgetbridge()?,
        ),
        // stored as it was sent
        ("a FIT file", ownhealth_devices::fit::JOB, fit_writer::ride()),
        // stored as a copy without its route, and the upload deleted
        (
            "a FIT file with a route",
            ownhealth_devices::fit::JOB,
            fit_writer::run_with_gps(),
        ),
    ])
}

/// The files of [`uploads`] and an export ZIP of each service.
fn every_upload() -> anyhow::Result<Vec<(&'static str, &'static str, Vec<u8>)>> {
    let mut every = uploads()?;
    let garmin = include_bytes!("../../../../fixtures/garmin/lucia-history.zip");
    let strava = include_bytes!("../../../../fixtures/strava/lucia-history.zip");
    let fitbit = include_bytes!("../../../../fixtures/fitbit/legacy.zip");
    every.push(("a Garmin export", "import.garmin_zip", garmin.to_vec()));
    every.push(("a Strava export", "import.strava_zip", strava.to_vec()));
    every.push(("a Fitbit export", "import.fitbit_takeout", fitbit.to_vec()));
    Ok(every)
}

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

/// Queues a job of `kind` and gives it to this worker.
async fn start(env: &Env, kind: &str, payload: &Value) -> anyhow::Result<Job> {
    let mut c = env.db.pool.acquire().await?;
    let id = jobs::enqueue(&mut c, kind, payload, EnqueueOptions::default()).await?;
    drop(c);
    let job = jobs::claim(&env.db.pool, "core", &env.ctx.worker_id, Some(&[kind.to_string()]))
        .await?
        .expect("claimed import");
    assert_eq!(Some(job.id), id);
    Ok(job)
}

/// Lucía's upload of `bytes`, with its import given to this worker.
async fn upload(env: &Env, kind: &str, bytes: &[u8]) -> anyhow::Result<Job> {
    let lucia = env.fam.profile("lucia");
    let sha = env.blobs.put_bytes(BlobOwner::Profile(lucia), bytes)?;
    let payload = json!({
        "profile_id": lucia.to_string(),
        "household_id": env.fam.household_id.to_string(),
        "blob_sha256": sha,
        "filename": "upload",
    });
    start(env, kind, &payload).await
}

/// One run of `job` by a worker that stops before it marks the job done.
async fn run(env: &Env, job: &Job) -> anyhow::Result<Value> {
    let import = jobs::handler_for(&job.kind).expect("import handler");
    Ok(import(env.ctx.clone(), job.clone()).await?.expect("import summary"))
}

/// One run of `job`, and the error when it has one.
async fn attempt(env: &Env, job: &Job) -> HandlerResult {
    let import = jobs::handler_for(&job.kind).expect("import handler");
    import(env.ctx.clone(), job.clone()).await
}

/// The state and the answer of the job, and how many review items there are.
async fn ended(env: &Env, job: &Job) -> anyhow::Result<(String, Option<Value>, i64)> {
    Ok(
        sqlx::query_as("select state, result, (select count(*) from review_item) from job where id = $1")
            .bind(job.id)
            .fetch_one(&env.db.pool)
            .await?,
    )
}

/// Every document, with its profile, its status and its file.
async fn documents(env: &Env) -> anyhow::Result<Vec<(Uuid, Option<Uuid>, String, String)>> {
    Ok(sqlx::query_as(
        "select id, profile_id, status, encode(blob_sha256, 'hex') from document order by created_at, id",
    )
    .fetch_all(&env.db.pool)
    .await?)
}

async fn let_the_lease_end(env: &Env, job: &Job) -> R {
    sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
        .bind(job.id)
        .execute(&env.db.pool)
        .await?;
    assert_eq!(jobs::reap_expired(&env.db.pool).await?, 1);
    Ok(())
}

/// Takes the saved answer off `job`: the job as it was before the commit, or as an older version left it.
async fn forget_the_answer(env: &Env, job: &Job) -> R {
    sqlx::query("update job set result = null, payload = payload - 'upload_released' where id = $1")
        .bind(job.id)
        .execute(&env.db.pool)
        .await?;
    Ok(())
}

/// The file is still there, or its document moved to Sam and the old copy waits for its removal, or that copy is gone.
/// Each time another run gives the saved answer, the end of the lease ends the job as done, and there is one document,
/// on the profile it belongs to now, with one copy of its file. Nobody is told that the import failed.
#[tokio::test]
async fn a_later_run_answers_from_the_saved_import() -> R {
    for (what, kind, bytes) in uploads()? {
        for now in ["there", "moved", "gone"] {
            let case = format!("{what}, {now}");
            let env = Env::new().await?;
            let (lucia, sam) = (env.fam.profile("lucia"), env.fam.profile("sam"));
            let has = |profile: Uuid, sha: &str| env.blobs.exists(BlobOwner::Profile(profile), sha);
            let job = upload(&env, kind, &bytes).await?;
            let saved = run(&env, &job).await?;
            let (state, result, _) = ended(&env, &job).await?;
            assert_eq!((state.as_str(), result.as_ref()), ("running", Some(&saved)), "{case}");
            let stored = documents(&env).await?;
            assert_eq!(stored.len(), 1, "{case}: {stored:?}");
            let (doc, _, status, file) = stored[0].clone();
            assert_eq!(saved["document_id"], json!(doc.to_string()), "{case}");
            let sent = sha256_of(&bytes);

            let mut owner = lucia;
            if now != "there" {
                owner = sam;
                let mut tx = env.db.pool.begin().await?;
                let user = env.fam.user("alex");
                ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, sam, user, None).await?;
                tx.commit().await?;
                assert!(has(lucia, &file), "{case}: the old copy went before its removal ran");
            }
            // what the move itself asked of somebody is not the import's
            let (_, _, items) = ended(&env, &job).await?;
            let removals = [DROP_MOVED_JOB.to_string(), REMOVE_UPLOAD_JOB.to_string()];
            if now == "gone" {
                jobs::drain(&env.ctx, "core", 10, Some(&removals)).await?;
                assert!(
                    !has(lucia, &sent),
                    "{case}: the import held its file after it was saved"
                );
            }

            let again = Job {
                attempts: 2,
                ..job.clone()
            };
            assert_eq!(run(&env, &again).await?, saved, "{case}");
            let_the_lease_end(&env, &job).await?;
            assert_eq!(
                ended(&env, &job).await?,
                ("done".to_string(), Some(saved), items),
                "{case}"
            );
            assert_eq!(
                documents(&env).await?,
                [(doc, Some(owner), status, file.clone())],
                "{case}"
            );

            jobs::drain(&env.ctx, "core", 10, Some(&removals)).await?;
            assert!(has(owner, &file), "{case}: the document lost its file");
            assert_eq!(has(lucia, &file), owner == lucia, "{case}: an old copy");
            assert_eq!(has(lucia, &sent), owner == lucia && sent == file, "{case}: the upload");
        }
    }
    Ok(())
}

/// The lease ran out while the first run still held the profile, so a second run waits for it. The import is saved
/// and its file withdrawn before the second run goes on: it gives the saved answer and brings nothing back.
#[tokio::test]
async fn a_run_that_waited_for_the_import_answers_from_it() -> R {
    for (what, kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let job = upload(&env, kind, &bytes).await?;
        let saved = run(&env, &job).await?;
        // as it was before the first run's commit: no answer, and the upload still there
        forget_the_answer(&env, &job).await?;
        let lucia = env.fam.profile("lucia");
        env.blobs.put_bytes(BlobOwner::Profile(lucia), &bytes)?;
        let mut first = env.db.pool.begin().await?;
        ownhealth_core::access::lock_profile_for_update(&mut first, lucia).await?;

        let import = jobs::handler_for(kind).expect("import handler");
        let again = Job {
            attempts: 2,
            ..job.clone()
        };
        let second = tokio::spawn(import(env.ctx.clone(), again));
        let mut waits = false;
        for _ in 0..200 {
            waits = sqlx::query_scalar(
                "select exists (select 1 from pg_locks l join pg_stat_activity a on a.pid = l.pid \
                 where not l.granted and a.datname = current_database())",
            )
            .fetch_one(&env.db.pool)
            .await?;
            if waits || second.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(waits, "{what}: the second run never waited for the first");
        sqlx::query("update job set result = $2 where id = $1")
            .bind(job.id)
            .bind(&saved)
            .execute(&mut *first)
            .await?;
        sqlx::query("update document set status = 'retracted', flags = flags - 'import'")
            .execute(&mut *first)
            .await?;
        first.commit().await?;

        assert_eq!(second.await??, Some(saved), "{what}");
        let stored = documents(&env).await?;
        assert_eq!(stored.len(), 1, "{what}: {stored:?}");
        assert_eq!(stored[0].2, "retracted", "{what}: the second run brought the file back");
    }
    Ok(())
}

/// How many documents and readings there are.
async fn saved_rows(env: &Env) -> anyhow::Result<(i64, i64)> {
    Ok(
        sqlx::query_as("select (select count(*) from document), (select count(*) from wearable_sample)")
            .fetch_one(&env.db.pool)
            .await?,
    )
}

/// Makes the attempt that `job` is on its last one.
async fn last_attempt(env: &Env, job: &mut Job) -> R {
    sqlx::query("update job set max_attempts = attempts where id = $1")
        .bind(job.id)
        .execute(&env.db.pool)
        .await?;
    job.max_attempts = job.attempts;
    Ok(())
}

/// The two ways to hold the row of a job: who ends it, and the sign of life of its worker.
const HOLDS_THE_JOB: [&str; 2] = [
    "select id from job where id = $1 for update",
    "update job set locked_until = locked_until where id = $1",
];

async fn hold_the_job(env: &Env, job: &Job, held: &'static str) -> anyhow::Result<Transaction<'static, Postgres>> {
    let mut holder = env.db.pool.begin().await?;
    let rows = sqlx::query(held).bind(job.id).execute(&mut *holder).await?;
    assert_eq!(rows.rows_affected(), 1, "{held}");
    Ok(holder)
}

/// One run of `job` while `holder` holds its row. The holder commits as soon as the import is seen to wait for it.
async fn run_until_it_waits(
    env: &Env,
    job: &Job,
    mut holder: Transaction<'static, Postgres>,
) -> anyhow::Result<HandlerResult> {
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let import = jobs::handler_for(&job.kind).expect("import handler");
    let running = tokio::spawn(import(env.ctx.clone(), job.clone()));
    let deadline = tokio::time::Instant::now() + LIMIT;
    loop {
        let waits: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
        )
        .bind(pid)
        .fetch_one(&env.db.pool)
        .await?;
        if waits || running.is_finished() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{}: the import neither asked for its job nor ended",
            job.kind
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    holder.commit().await?;
    Ok(running.await?)
}

/// What a step that must not wait for a held row gets, however slow the machine is.
const LIMIT: Duration = Duration::from_secs(20);
/// An import waits for its job for half a second. A slow machine can let that pass before the test lets go of the row,
/// so one of this many runs has to end by itself.
const TRIES: usize = 5;
const REPORTED: &str = "reported as failed";
const HELD: &str = "something else was using its job";

/// The lease of an upload's last attempt ends, and somebody is told that the import failed. When its worker goes on
/// after that, it saves nothing: there is no document and no reading, and the job and its one item stay as they are.
/// The same when the job still owes the removal of its file and is only `failed`.
#[tokio::test]
async fn an_upload_that_was_reported_as_failed_saves_nothing_afterwards() -> R {
    for (what, kind, bytes) in every_upload()? {
        for owes_a_removal in [false, true] {
            let case = format!("{what}, owes a removal {owes_a_removal}");
            let env = Env::new().await?;
            let mut job = upload(&env, kind, &bytes).await?;
            last_attempt(&env, &mut job).await?;
            if owes_a_removal {
                sqlx::raw_sql(
                    "create function no_removal() returns trigger language plpgsql as $$ begin \
                       if new.kind = 'blobs.remove_upload' then raise exception 'no removal now'; end if; \
                       return new; end $$; \
                     create trigger no_removal before insert on job for each row execute function no_removal()",
                )
                .execute(&env.db.pool)
                .await?;
            }
            let (before, (_, _, items)) = (saved_rows(&env).await?, ended(&env, &job).await?);
            let_the_lease_end(&env, &job).await?;
            let state = if owes_a_removal { "failed" } else { "dead" };
            let told = (state.to_string(), None, items + 1);
            assert_eq!(ended(&env, &job).await?, told, "{case}: before the import");

            let answer = attempt(&env, &job).await;
            assert_eq!(
                saved_rows(&env).await?,
                before,
                "{case}: saved after somebody was told that it failed"
            );
            let refused = answer.expect_err("the import answers with an error");
            assert!(refused.message.contains(REPORTED), "{case}: {}", refused.message);
            // its worker reports that error on a job that is no longer its own
            jobs::fail(&env.db.pool, &job, &refused, &env.ctx.worker_id).await?;
            assert_eq!(ended(&env, &job).await?, told, "{case}: after the import");
        }
    }
    Ok(())
}

/// The same for a job that reads a stored file again: the document gets no reading and no import mark.
#[tokio::test]
async fn a_stored_file_that_was_reported_as_failed_is_not_imported_afterwards() -> R {
    for (what, kind, bytes) in every_upload()? {
        for state in ["dead", "failed"] {
            let case = format!("{what}, {state}");
            let env = Env::new().await?;
            let (doc, last) = read_again(&env, kind, &bytes).await?;
            let (_, _, items) = ended(&env, &last).await?;
            let_the_lease_end(&env, &last).await?;
            sqlx::query("update job set state = $2 where id = $1")
                .bind(last.id)
                .bind(state)
                .execute(&env.db.pool)
                .await?;
            let told = (state.to_string(), None, items + 1);
            assert_eq!(ended(&env, &last).await?, told, "{case}: before the import");

            let answer = attempt(&env, &last).await;
            let marked: bool = sqlx::query_scalar("select flags ? 'import' from document where id = $1")
                .bind(doc)
                .fetch_one(&env.db.pool)
                .await?;
            assert_eq!(
                (readings(&env, doc).await?, marked),
                (0, false),
                "{case}: saved after somebody was told that it failed"
            );
            let refused = answer.expect_err("the import answers with an error");
            assert!(refused.message.contains(REPORTED), "{case}: {}", refused.message);
            assert_eq!(ended(&env, &last).await?, told, "{case}: after the import");
        }
    }
    Ok(())
}

/// The failure of an upload's last attempt is recorded and nobody was told yet when the import is saved after all. The
/// pass that would tell somebody ends the job as done.
#[tokio::test]
async fn an_upload_saved_before_its_item_was_filed_ends_done() -> R {
    for (what, kind, bytes) in every_upload()? {
        let env = Env::new().await?;
        let mut job = upload(&env, kind, &bytes).await?;
        last_attempt(&env, &mut job).await?;
        sqlx::query(
            "update job set state = 'failed', last_error = 'JobError: lease expired', finished_at = now(), \
             locked_by = null, locked_until = null where id = $1",
        )
        .bind(job.id)
        .execute(&env.db.pool)
        .await?;
        let saved = attempt(&env, &job).await;
        let saved = saved.unwrap_or_else(|e| panic!("{what}: {}", e.message));
        let (_, _, items) = ended(&env, &job).await?;
        assert_eq!(jobs::reap_expired(&env.db.pool).await?, 1, "{what}");
        assert_eq!(ended(&env, &job).await?, ("done".to_string(), saved, items), "{what}");
    }
    Ok(())
}

/// Somebody is telling that the import failed while the import comes to its end: that transaction holds the job, and
/// its item is not committed yet. The import waits for it and then saves nothing.
#[tokio::test]
async fn an_upload_waits_for_who_is_reporting_its_failure() -> R {
    for (what, kind, bytes) in every_upload()? {
        for state in ["dead", "failed"] {
            let case = format!("{what}, {state}");
            let mut errors = Vec::new();
            loop {
                assert!(errors.len() < TRIES, "{case}: no run saw the report: {errors:?}");
                let env = Env::new().await?;
                let job = upload(&env, kind, &bytes).await?;
                let before = saved_rows(&env).await?;
                let mut reporter = hold_the_job(&env, &job, HOLDS_THE_JOB[0]).await?;
                let item = ReviewItemIn {
                    kind: "job_failed".into(),
                    household_id: Some(env.fam.household_id),
                    profile_id: Some(env.fam.profile("lucia")),
                    payload: json!({"job_id": job.id, "kind": kind}),
                    ..ReviewItemIn::default()
                };
                create_item(&mut reporter, &item).await?;
                sqlx::query(
                    "update job set state = $2, finished_at = now(), locked_by = null, locked_until = null \
                     where id = $1",
                )
                .bind(job.id)
                .bind(state)
                .execute(&mut *reporter)
                .await?;
                let answer = run_until_it_waits(&env, &job, reporter).await?;
                assert_eq!(saved_rows(&env).await?, before, "{case}: saved beside the report");
                let refused = answer.expect_err("the import answers with an error").message;
                if refused.contains(REPORTED) {
                    break;
                }
                assert!(refused.contains(HELD), "{case}: {refused}");
                errors.push(refused);
            }
        }
    }
    Ok(())
}

/// Somebody holds the job of an upload for long. The import gives up after a moment, while the row is still held, and
/// leaves nothing: no document, no reading and no answer. The upload stays, and the next run saves the import, once.
#[tokio::test]
async fn an_upload_whose_job_is_held_saves_nothing_and_runs_again() -> R {
    for (what, kind, bytes) in every_upload()? {
        for held in HOLDS_THE_JOB {
            let case = format!("{what}: {held}");
            let env = Env::new().await?;
            let job = upload(&env, kind, &bytes).await?;
            let before = saved_rows(&env).await?;
            let holder = hold_the_job(&env, &job, held).await?;
            let ended_beside = tokio::time::timeout(LIMIT, attempt(&env, &job)).await;
            holder.rollback().await?;
            let Ok(answer) = ended_beside else {
                panic!("{case}: the import waited as long as its job was held");
            };
            assert_eq!(saved_rows(&env).await?, before, "{case}: saved without its job");
            let refused = answer.expect_err("the import answers with an error");
            assert!(refused.message.contains(HELD), "{case}: {}", refused.message);
            assert!(!refused.permanent, "{case}: it never runs again");
            let (state, result, _) = ended(&env, &job).await?;
            assert_eq!((state.as_str(), result), ("running", None), "{case}");

            let removals = [HOLD_JOB.to_string(), REMOVE_UPLOAD_JOB.to_string()];
            jobs::drain(&env.ctx, "core", 10, Some(&removals)).await?;
            let lucia = BlobOwner::Profile(env.fam.profile("lucia"));
            assert!(
                env.blobs.exists(lucia, &sha256_of(&bytes)),
                "{case}: the refusal let the upload go"
            );
            let saved = run(&env, &job).await?;
            let (documents, readings) = saved_rows(&env).await?;
            assert_eq!(documents, before.0 + 1, "{case}");
            assert!(readings > before.1, "{case}: no reading was saved");
            assert_eq!(run(&env, &job).await?, saved, "{case}: a later run");
            assert_eq!(saved_rows(&env).await?, (documents, readings), "{case}: saved twice");
            let (state, result, _) = ended(&env, &job).await?;
            assert_eq!((state.as_str(), result), ("running", Some(saved)), "{case}");
        }
    }
    Ok(())
}

/// Somebody holds the job of an upload for a moment, as the sign of life of its worker does. The import waits for it
/// and is saved.
#[tokio::test]
async fn an_upload_outlasts_a_short_hold_of_its_job() -> R {
    for (what, kind, bytes) in every_upload()? {
        for held in HOLDS_THE_JOB {
            let case = format!("{what}: {held}");
            let mut errors = Vec::new();
            loop {
                assert!(errors.len() < TRIES, "{case}: no run was saved: {errors:?}");
                let env = Env::new().await?;
                let job = upload(&env, kind, &bytes).await?;
                let (documents, readings) = saved_rows(&env).await?;
                let holder = hold_the_job(&env, &job, held).await?;
                match run_until_it_waits(&env, &job, holder).await? {
                    Ok(answer) => {
                        let now = saved_rows(&env).await?;
                        assert!(now.0 == documents + 1 && now.1 > readings, "{case}: {now:?}");
                        let (state, result, _) = ended(&env, &job).await?;
                        assert_eq!((state.as_str(), result), ("running", answer), "{case}");
                        break;
                    }
                    Err(refused) => {
                        assert!(refused.message.contains(HELD), "{case}: {}", refused.message);
                        errors.push(refused.message);
                    }
                }
            }
        }
    }
    Ok(())
}

/// A job that reads a stored file again saves no answer, for a retraction can count on it to run once more.
#[tokio::test]
async fn an_import_again_of_a_stored_file_saves_no_answer() -> R {
    for (what, kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let first = upload(&env, kind, &bytes).await?;
        let doc = run(&env, &first).await?["document_id"].clone();
        let again = start(&env, kind, &json!({"document_id": doc})).await?;
        assert_eq!(run(&env, &again).await?["document_id"], doc, "{what}");
        let (state, result, _) = ended(&env, &again).await?;
        assert_eq!((state.as_str(), result), ("running", None), "{what}");
    }
    Ok(())
}

/// A job that an older version ran has no saved answer: on its last attempt it still ends dead, and somebody is told.
#[tokio::test]
async fn an_upload_without_a_saved_answer_still_ends_dead() -> R {
    for (what, kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let job = upload(&env, kind, &bytes).await?;
        run(&env, &job).await?;
        forget_the_answer(&env, &job).await?;
        sqlx::query("update job set max_attempts = attempts where id = $1")
            .bind(job.id)
            .execute(&env.db.pool)
            .await?;
        let (_, _, items) = ended(&env, &job).await?;
        let_the_lease_end(&env, &job).await?;
        assert_eq!(
            ended(&env, &job).await?,
            ("dead".to_string(), None, items + 1),
            "{what}"
        );
    }
    Ok(())
}

/// The stored file of an upload whose import is done, as a move or a retraction leaves it: without its readings and
/// its import mark. What the first import wrote about the file stays. The job that reads it again has one attempt and
/// is given to this worker.
async fn read_again(env: &Env, kind: &str, bytes: &[u8]) -> anyhow::Result<(Uuid, Job)> {
    let first = upload(env, kind, bytes).await?;
    let answer = run(env, &first).await?;
    jobs::complete(&env.db.pool, &first, &env.ctx.worker_id, Some(&answer)).await?;
    let doc: Uuid = answer["document_id"].as_str().expect("document").parse()?;
    sqlx::query("update document set flags = flags - 'import' where id = $1")
        .bind(doc)
        .execute(&env.db.pool)
        .await?;
    sqlx::query("delete from wearable_sample where document_id = $1")
        .bind(doc)
        .execute(&env.db.pool)
        .await?;
    let mut again = start(env, kind, &json!({"document_id": doc.to_string()})).await?;
    sqlx::query("update job set max_attempts = attempts where id = $1")
        .bind(again.id)
        .execute(&env.db.pool)
        .await?;
    again.max_attempts = again.attempts;
    Ok((doc, again))
}

async fn readings(env: &Env, doc: Uuid) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("select count(*) from wearable_sample where document_id = $1")
            .bind(doc)
            .fetch_one(&env.db.pool)
            .await?,
    )
}

/// A stored file is read again, and the worker stops on the last attempt after the commit that saved the readings, or
/// fails there: the job is done and nobody is told that it failed. Without that commit it ends dead, and what the first
/// import wrote about the file does not hide it.
#[tokio::test]
async fn a_last_attempt_that_saved_a_stored_file_again_ends_done() -> R {
    for (what, kind, bytes) in uploads()? {
        for (saved, expired) in [(true, true), (true, false), (false, true), (false, false)] {
            let case = format!("{what}, saved {saved}, expired {expired}");
            let env = Env::new().await?;
            let (doc, last) = read_again(&env, kind, &bytes).await?;
            let (_, _, items) = ended(&env, &last).await?;
            if saved {
                run(&env, &last).await?;
            }
            assert_eq!(readings(&env, doc).await? > 0, saved, "{case}: the readings");
            if expired {
                let_the_lease_end(&env, &last).await?;
            } else {
                let lost = jobs::JobError::permanent("the connection was lost");
                jobs::fail(&env.db.pool, &last, &lost, &env.ctx.worker_id).await?;
            }
            let (state, told) = if saved { ("done", 0) } else { ("dead", 1) };
            assert_eq!(
                ended(&env, &last).await?,
                (state.to_string(), None, items + told),
                "{case}"
            );
        }
    }
    Ok(())
}

/// The run saved the readings, and before its job ends another change takes them away and clears the mark. The import
/// is owed again, so the job does not end as done for what it saved before.
#[tokio::test]
async fn readings_that_left_a_stored_file_again_do_not_end_its_job_as_done() -> R {
    for (what, kind, bytes) in uploads()? {
        let env = Env::new().await?;
        let (doc, last) = read_again(&env, kind, &bytes).await?;
        run(&env, &last).await?;
        let mut tx = env.db.pool.begin().await?;
        ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut tx, doc, "read again").await?;
        tx.commit().await?;
        assert_eq!(readings(&env, doc).await?, 0, "{what}");
        let (_, _, items) = ended(&env, &last).await?;
        let_the_lease_end(&env, &last).await?;
        assert_eq!(
            ended(&env, &last).await?,
            ("dead".to_string(), None, items + 1),
            "{what}"
        );
    }
    Ok(())
}
