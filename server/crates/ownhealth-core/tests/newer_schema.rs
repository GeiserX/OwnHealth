//! A server or a worker that was running when a newer version upgraded the database writes no correction
//! and stores no result (#530, #520): it does not know what the newer schema records.

mod common;

use std::path::Path;
use std::time::Duration;

use common::*;
use ownhealth_core::Error;
use ownhealth_core::jobs::{EnqueueOptions, JobContext, claim, enqueue, reap_expired, register_handler, run_one};
use ownhealth_core::migrate::{self, Migration};
use ownhealth_core::observations::{CommitOptions, commit_observation, supersede_observation};
use ownhealth_core::provenance::SrcRef;
use ownhealth_core::records::{RecordIn, RecordOptions, add_record, supersede_record};
use ownhealth_core::sources;
use ownhealth_core::testing::TestDb;
use regex::Regex;
use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

const FUTURE: &str = "insert into schema_migrations (version, name, checksum) values (9999, 'future', 'synthetic')";

fn src() -> SrcRef {
    SrcRef::New(manual_src())
}

/// A profile with one stored result: (profile, result).
async fn stored(pool: &PgPool) -> anyhow::Result<(Uuid, Uuid)> {
    let mut tx = pool.begin().await?;
    let alex = family(&mut tx).await?.profile("alex");
    let id = commit_observation(&mut tx, &obs(alex, "97"), &src(), CommitOptions::new("person"))
        .await?
        .id;
    tx.commit().await?;
    Ok((alex, id))
}

/// Correct the result in a transaction of its own.
async fn correct(conn: &mut PgConnection, alex: Uuid, old: Uuid, value: &str) -> ownhealth_core::Result<Uuid> {
    let mut tx = conn.begin().await?;
    let new = obs(alex, value);
    let done = supersede_observation(&mut tx, old, &new, &src(), "person", "typo", None).await?;
    tx.commit().await?;
    Ok(done.id)
}

async fn versions(pool: &PgPool) -> anyhow::Result<Vec<(Uuid, String)>> {
    Ok(
        sqlx::query_as("select id, status from observation order by recorded_at, id")
            .fetch_all(pool)
            .await?,
    )
}

/// A connection that has prepared nothing yet, as another process has.
async fn fresh(pool: &PgPool) -> anyhow::Result<PgConnection> {
    Ok(PgConnection::connect_with(&pool.connect_options()).await?)
}

/// Wait until a session of this database waits for a lock with a statement that contains `sql`.
async fn blocked(pool: &PgPool, sql: &str) -> R {
    for _ in 0..200 {
        let found: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and strpos(query, $1) > 0 and pid <> pg_backend_pid())",
        )
        .bind(sql)
        .fetch_one(pool)
        .await?;
        if found {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("nothing waits for a lock with {sql:?}")
}

#[tokio::test]
async fn a_correction_of_a_result_is_refused_on_a_newer_schema() -> R {
    let db = TestDb::new().await?;
    let (alex, old) = stored(&db.pool).await?;
    sqlx::query(FUTURE).execute(&db.pool).await?;
    let mut c = db.pool.acquire().await?;
    let refused = correct(&mut c, alex, old, "98").await;
    assert!(
        matches!(&refused, Err(Error::SchemaNewer(v)) if *v == [9999]),
        "{refused:?}"
    );
    assert_eq!(versions(&db.pool).await?, [(old, "current".to_string())]);
    Ok(())
}

#[tokio::test]
async fn a_correction_of_another_record_is_refused_on_a_newer_schema() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let alex = family(&mut tx).await?.profile("alex");
    let condition = |name: &str| RecordIn::from_json("condition", json!({"profile_id": alex, "text": name}));
    let old = add_record(
        &mut tx,
        &condition("Synthetic condition")?,
        &src(),
        RecordOptions::new("person"),
    )
    .await?
    .id;
    tx.commit().await?;
    let new = condition("Synthetic condition, corrected")?;

    let mut tx = db.pool.begin().await?;
    sqlx::query(FUTURE).execute(&mut *tx).await?;
    let refused = supersede_record(&mut tx, old, &new, &src(), "person", "typo").await;
    assert!(matches!(refused, Err(Error::SchemaNewer(_))), "{refused:?}");
    tx.rollback().await?;

    // control: the same correction is saved on the schema this process knows
    let mut tx = db.pool.begin().await?;
    supersede_record(&mut tx, old, &new, &src(), "person", "typo").await?;
    Ok(())
}

#[tokio::test]
async fn a_migration_waits_for_a_correction_and_the_next_one_is_refused() -> R {
    let db = TestDb::new().await?;
    let (alex, old) = stored(&db.pool).await?;
    let mut writer = db.pool.begin().await?;
    let first = supersede_observation(&mut writer, old, &obs(alex, "98"), &src(), "person", "typo", None)
        .await?
        .id;

    let sql = "alter table observation add column future_note text";
    let mut newer = migrate::embedded()?;
    newer.push(Migration {
        version: 9999,
        name: "future".into(),
        sql: sql.into(),
        checksum: "synthetic".into(),
    });
    let pool = db.pool.clone();
    let upgrade = tokio::spawn(async move { migrate::migrate(&pool, &newer).await });
    blocked(&db.pool, sql).await?;
    assert!(!upgrade.is_finished(), "the migration did not wait for the correction");
    writer.commit().await?;
    assert_eq!(upgrade.await??, [9999]);

    let before = versions(&db.pool).await?;
    let refused = correct(&mut fresh(&db.pool).await?, alex, first, "99").await;
    assert!(matches!(refused, Err(Error::SchemaNewer(_))), "{refused:?}");
    assert_eq!(versions(&db.pool).await?, before);
    Ok(())
}

/// The correction starts while the migration is still open, so nothing it can read names the new version
/// yet. It waits for the table and must look again once it has it.
#[tokio::test]
async fn a_correction_that_waited_for_a_migration_is_refused() -> R {
    let db = TestDb::new().await?;
    let (alex, old) = stored(&db.pool).await?;
    let mut upgrade = db.pool.begin().await?;
    sqlx::query("alter table observation add column future_note text")
        .execute(&mut *upgrade)
        .await?;
    sqlx::query(FUTURE).execute(&mut *upgrade).await?;

    let mut other = fresh(&db.pool).await?;
    let late = tokio::spawn(async move { correct(&mut other, alex, old, "98").await });
    blocked(&db.pool, "from observation where id = $1 for update").await?;
    upgrade.commit().await?;
    let refused = late.await?;
    assert!(matches!(refused, Err(Error::SchemaNewer(_))), "{refused:?}");
    assert_eq!(versions(&db.pool).await?, [(old, "current".to_string())]);
    Ok(())
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct JobRow {
    state: String,
    attempts: i32,
    waits: bool,
}

async fn job_row(pool: &PgPool, id: i64) -> anyhow::Result<JobRow> {
    Ok(
        sqlx::query_as("select state, attempts, run_after > now() as waits from job where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

fn ready() -> JobRow {
    JobRow {
        state: "queued".into(),
        attempts: 0,
        waits: false,
    }
}

async fn queue(pool: &PgPool, kind: &str, payload: serde_json::Value) -> anyhow::Result<i64> {
    let mut c = pool.acquire().await?;
    enqueue(&mut c, kind, &payload, EnqueueOptions::default())
        .await?
        .ok_or_else(|| anyhow::anyhow!("not queued"))
}

#[tokio::test]
async fn a_worker_takes_no_job_on_a_newer_schema() -> R {
    let db = TestDb::new().await?;
    let id = queue(&db.pool, "test.newer_claim", json!({})).await?;
    let kinds = ["test.newer_claim".to_string()];
    sqlx::query(FUTURE).execute(&db.pool).await?;
    let taken = claim(&db.pool, "core", "older", Some(&kinds)).await?;
    assert!(taken.is_none(), "{taken:?}");
    assert_eq!(reap_expired(&db.pool).await?, 0);
    assert_eq!(job_row(&db.pool, id).await?, ready());

    // control: a worker that knows every migration takes it
    sqlx::query("delete from schema_migrations where version = 9999")
        .execute(&db.pool)
        .await?;
    let taken = claim(&db.pool, "core", "current", Some(&kinds)).await?;
    assert_eq!(taken.map(|j| (j.id, j.attempts)), Some((id, 1)));
    Ok(())
}

/// The upgrade lands after the worker took the job: the result is not stored, and the job goes back at
/// once with the attempt it had. It has one try only, so a wait that counted as a failure would end it.
#[tokio::test]
async fn a_job_that_stores_a_result_after_the_upgrade_goes_back_to_the_queue() -> R {
    register_handler("test.newer_store", |ctx, job| {
        Box::pin(async move {
            let alex = job.uuid("profile_id")?;
            sqlx::query(FUTURE).execute(&ctx.pool).await?;
            let mut tx = ctx.pool.begin().await?;
            commit_observation(&mut tx, &obs(alex, "98"), &src(), CommitOptions::new("auto")).await?;
            tx.commit().await?;
            Ok(None)
        })
    });
    let db = TestDb::new().await?;
    let (alex, old) = stored(&db.pool).await?;
    let id = queue(&db.pool, "test.newer_store", json!({"profile_id": alex.to_string()})).await?;
    sqlx::query("update job set max_attempts = 1 where id = $1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    let dir = tempfile::tempdir()?;
    let rt = ownhealth_core::Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let ctx: JobContext = rt.job_context();
    let ran = run_one(&ctx, "core", Some(&["test.newer_store".to_string()])).await?;
    assert_eq!(ran.map(|j| j.id), Some(id));
    assert_eq!(versions(&db.pool).await?, [(old, "current".to_string())]);
    assert_eq!(reap_expired(&db.pool).await?, 0, "a job that waits is not a dead one");
    assert_eq!(job_row(&db.pool, id).await?, ready());
    let error: Option<String> = sqlx::query_scalar("select last_error from job where id = $1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert!(
        error.as_deref().is_some_and(|e| e.starts_with("SchemaNewerError")),
        "{error:?}"
    );
    Ok(())
}

/// A poll records its failure on the source and ends, except when it must wait for the current version.
#[tokio::test]
async fn a_poll_that_stores_a_result_after_the_upgrade_goes_back_to_the_queue() -> R {
    sources::register();
    sources::register_poller("gadgetbridge", |ctx, source| {
        Box::pin(async move {
            let alex = source
                .profile_id
                .ok_or_else(|| ownhealth_core::jobs::JobError::permanent("no profile"))?;
            sqlx::query(FUTURE).execute(&ctx.pool).await?;
            let mut tx = ctx.pool.begin().await?;
            commit_observation(&mut tx, &obs(alex, "98"), &src(), CommitOptions::new("auto")).await?;
            tx.commit().await?;
            Ok(sources::RunOutcome::default())
        })
    });
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let new = sources::NewSource {
        profile_id: Some(f.profile("alex")),
        ..sources::NewSource::new(f.household_id, "gadgetbridge", "Synthetic band")
    };
    let source = sources::create_source(&mut c, &new).await?;
    let id = sources::enqueue_poll(&mut c, source).await?;
    let id = id.ok_or_else(|| anyhow::anyhow!("not queued"))?;
    let dir = tempfile::tempdir()?;
    let rt = ownhealth_core::Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let ran = run_one(&rt.job_context(), "core", Some(&[sources::POLL_JOB.to_string()])).await?;
    assert_eq!(ran.map(|j| j.id), Some(id));
    assert!(versions(&db.pool).await?.is_empty());
    assert_eq!(job_row(&db.pool, id).await?, ready());
    assert_eq!(sources::list_runs(&mut c, source, 1).await?[0].status, "error");
    Ok(())
}

/// The updates in `source` that replace a version: how many, and the text of those with no check after
/// them in the same function.
fn replacements(source: &str) -> anyhow::Result<(usize, Vec<String>)> {
    let update =
        Regex::new(r"update\s+\{?\w+\}?\s+set\s+status\s*=\s*(?:'superseded'|\$\d+[^;\x22]{0,80}superseded_at)")?;
    let mut all = 0;
    let mut open = Vec::new();
    for m in update.find_iter(source) {
        all += 1;
        let rest = &source[m.start()..];
        let body = &rest[..rest.find("\n}").unwrap_or(rest.len())];
        if !body.contains("refuse_newer_schema(") {
            open.push(m.as_str().to_string());
        }
    }
    Ok((all, open))
}

fn sources(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            sources(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// A new record kind that replaces its versions with SQL of its own must refuse a newer schema too.
#[test]
fn every_update_that_replaces_a_version_checks_the_schema() -> R {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let (mut all, mut open) = (0, Vec::new());
    for krate in std::fs::read_dir(&crates)? {
        let src = krate?.path().join("src");
        if !src.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        sources(&src, &mut files)?;
        for file in files {
            let (n, found) = replacements(&std::fs::read_to_string(&file)?)?;
            all += n;
            let name = file.strip_prefix(&crates)?.to_string_lossy().into_owned();
            open.extend(found.into_iter().map(|sql| format!("{name}: {sql}")));
        }
    }
    assert!(
        all >= 9,
        "the scan found only {all} updates, so it no longer reads the code"
    );
    assert!(open.is_empty(), "no refuse_newer_schema after: {open:#?}");
    Ok(())
}

#[test]
fn the_scan_finds_an_update_without_the_check() -> R {
    let sql = "sqlx::query(\"update made_up set status = 'superseded' where id = $1\")";
    let bound = "sqlx::query(\"update made_up set status = $2, superseded_at = now() where id = $1\")";
    for update in [sql, bound] {
        let without = format!("fn a() {{\n    {update};\n}}\nfn b() {{\n    refuse_newer_schema(c);\n}}\n");
        assert_eq!(replacements(&without)?.1.len(), 1, "{without}");
        let with = format!("fn a() {{\n    {update};\n    refuse_newer_schema(c);\n}}\n");
        assert_eq!(replacements(&with)?, (1, Vec::new()), "{with}");
    }
    let other = "sqlx::query(\"update review_item set status = $2 where id = $1\")";
    assert_eq!(replacements(other)?.0, 0);
    Ok(())
}
