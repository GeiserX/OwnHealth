//! Ported from tests/test_jobs.py (the queue itself; the lane handlers have their own tests).

mod common;

use std::time::Duration;

use common::*;
use ownhealth_core::jobs::{
    self, EnqueueOptions, Job, JobContext, JobError, claim, enqueue, register_handler, run_one,
};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use sqlx::{Acquire, PgPool};

fn handlers() {
    register_handler("test.ok", |_ctx, job| {
        Box::pin(async move { Ok(Some(json!({"seen": job.payload["n"]}))) })
    });
    register_handler("test.flaky", |_ctx, _job| {
        Box::pin(async { Err(JobError::typed("RuntimeError", "temporary")) })
    });
    register_handler("test.bad_input", |_ctx, _job| {
        Box::pin(async { Err(JobError::permanent("unreadable file")) })
    });
    register_handler("test.panics", |_ctx, _job| Box::pin(async { panic!("handler bug") }));
}

async fn setup() -> anyhow::Result<(TestDb, JobContext, tempfile::TempDir)> {
    handlers();
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let settings = db.settings(dir.path())?;
    let rt = ownhealth_core::Runtime::with_pool(settings, db.pool.clone())?;
    let ctx = JobContext {
        worker_id: "test-worker".into(),
        ..rt.job_context()
    };
    Ok((db, ctx, dir))
}

async fn add(pool: &PgPool, kind: &str, payload: Value, opts: EnqueueOptions<'_>) -> anyhow::Result<Option<i64>> {
    let mut c = pool.acquire().await?;
    Ok(enqueue(&mut c, kind, &payload, opts).await?)
}

#[derive(Debug, sqlx::FromRow)]
struct State {
    state: String,
    attempts: i32,
    last_error: Option<String>,
    result: Option<Value>,
    later: bool,
}

async fn state(pool: &PgPool, id: i64) -> anyhow::Result<State> {
    Ok(
        sqlx::query_as("select state, attempts, last_error, result, run_after > now() as later from job where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

fn only(kind: &str) -> Vec<String> {
    vec![kind.to_string()]
}

#[tokio::test]
async fn enqueue_dedupes_while_queued() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let mut tx = c.begin().await?;
    let a = enqueue(
        &mut tx,
        "test.ok",
        &json!({"n": 1}),
        EnqueueOptions::dedupe("state.rebuild:x"),
    )
    .await?;
    let b = enqueue(
        &mut tx,
        "test.ok",
        &json!({"n": 2}),
        EnqueueOptions::dedupe("state.rebuild:x"),
    )
    .await?;
    tx.commit().await?;
    assert!(a.is_some() && b.is_none());
    sqlx::query("update job set state = 'done' where id = $1")
        .bind(a)
        .execute(&mut *c)
        .await?;
    assert!(
        enqueue(
            &mut c,
            "test.ok",
            &json!({"n": 3}),
            EnqueueOptions::dedupe("state.rebuild:x")
        )
        .await?
        .is_some()
    );
    Ok(())
}

/// A job asked for after a write runs after that write commits (#375). A queued job with the key is
/// enough, and no worker can claim it before the commit; a running one may have read the old rows,
/// so one follow-up waits behind it, and with both running the job is added with no key.
#[tokio::test]
async fn enqueue_after_commit_never_leans_on_a_running_job() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let key = "state.rebuild:after";
    let keys = async || -> anyhow::Result<Vec<(Option<String>, String)>> {
        Ok(
            sqlx::query_as("select dedupe_key, state from job where kind = 'test.ok' order by id")
                .fetch_all(&db.pool)
                .await?,
        )
    };
    let mut c = db.pool.acquire().await?;
    jobs::enqueue_after_commit(&mut c, "test.ok", &json!({"n": 1}), key).await?;
    assert_eq!(keys().await?, [(Some(key.into()), "queued".into())]);

    // queued: no second job, and the queued one waits for this transaction before a worker takes it
    let mut tx = c.begin().await?;
    jobs::enqueue_after_commit(&mut tx, "test.ok", &json!({"n": 2}), key).await?;
    assert!(
        claim(&db.pool, "core", "w1", Some(only("test.ok").as_slice()))
            .await?
            .is_none(),
        "claimed before the commit"
    );
    tx.commit().await?;
    assert_eq!(keys().await?.len(), 1);
    let running = claim(&db.pool, "core", "w1", Some(only("test.ok").as_slice())).await?;
    assert!(running.is_some());

    // running: a follow-up waits behind it
    jobs::enqueue_after_commit(&mut c, "test.ok", &json!({"n": 3}), key).await?;
    let next = format!("{key}{}", jobs::FOLLOW_UP_SUFFIX);
    assert_eq!(
        keys().await?,
        [
            (Some(key.into()), "running".into()),
            (Some(next.clone()), "queued".into())
        ]
    );
    // the follow-up queued: it is enough again
    jobs::enqueue_after_commit(&mut c, "test.ok", &json!({"n": 4}), key).await?;
    assert_eq!(keys().await?.len(), 2);

    // both running: the job is added with no key
    assert!(
        claim(&db.pool, "core", "w2", Some(only("test.ok").as_slice()))
            .await?
            .is_some()
    );
    jobs::enqueue_after_commit(&mut c, "test.ok", &json!({"n": 5}), key).await?;
    assert_eq!(
        keys().await?,
        [
            (Some(key.into()), "running".into()),
            (Some(next), "running".into()),
            (None, "queued".into())
        ]
    );
    Ok(())
}

#[tokio::test]
async fn run_success_and_retry_with_backoff() -> R {
    let (db, ctx, _dir) = setup().await?;
    let ok = add(&db.pool, "test.ok", json!({"n": 7}), EnqueueOptions::default())
        .await?
        .unwrap_or_default();
    let flaky = add(
        &db.pool,
        "test.flaky",
        json!({"n": 0}),
        EnqueueOptions {
            max_attempts: 2,
            ..Default::default()
        },
    )
    .await?
    .unwrap_or_default();
    assert_eq!(
        run_one(&ctx, "core", Some(only("test.ok").as_slice()))
            .await?
            .map(|j| j.id),
        Some(ok)
    );
    let s = state(&db.pool, ok).await?;
    assert!(s.state == "done" && s.result == Some(json!({"seen": 7})));
    assert_eq!(
        run_one(&ctx, "core", Some(&only("test.flaky"))).await?.map(|j| j.id),
        Some(flaky)
    );
    let s = state(&db.pool, flaky).await?;
    assert!(s.state == "queued" && s.attempts == 1 && s.later);
    assert_eq!(s.last_error.as_deref(), Some("RuntimeError: temporary"));
    assert!(
        run_one(&ctx, "core", Some(&only("test.flaky"))).await?.is_none(),
        "backoff: not ready yet"
    );
    Ok(())
}

#[tokio::test]
async fn a_dead_job_files_a_review_item_and_trusts_no_payload_id() -> R {
    let (db, ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    drop(c);
    let pid = f.profile("alex").to_string();
    let cases = [
        (json!({"profile_id": pid}), Some(f.household_id), true),
        (
            json!({"profile_id": pid, "document_id": "00000000-0000-0000-0000-000000000000"}),
            Some(f.household_id),
            true,
        ),
        (
            json!({"profile_id": pid, "document_id": "not-a-uuid"}),
            Some(f.household_id),
            true,
        ),
        (json!({"profile_id": "not-a-uuid"}), None, false),
        (
            json!({"household_id": "00000000-0000-0000-0000-000000000000"}),
            None,
            false,
        ),
        (json!({"household_id": 7}), None, false),
    ];
    for (payload, household, has_profile) in cases {
        let jid = add(&db.pool, "test.bad_input", payload.clone(), EnqueueOptions::default())
            .await?
            .unwrap_or_default();
        run_one(&ctx, "core", Some(&only("test.bad_input"))).await?;
        let s = state(&db.pool, jid).await?;
        assert_eq!(s.state, "dead", "{payload}");
        assert_eq!(s.last_error.as_deref(), Some("PermanentJobError: unreadable file"));
        let item: (String, Option<uuid::Uuid>, Option<uuid::Uuid>, Option<uuid::Uuid>, Value) = sqlx::query_as(
            "select kind, household_id, profile_id, document_id, payload from review_item where payload->>'job_id' = $1",
        )
        .bind(jid.to_string())
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(item.0, "job_failed");
        assert_eq!(item.1, household, "{payload}");
        assert_eq!(item.2.is_some(), has_profile, "{payload}");
        assert_eq!(item.3, None);
        assert_eq!(
            item.4["payload_document_id"],
            payload.get("document_id").cloned().unwrap_or(Value::Null)
        );
        assert_eq!(item.4["error"], "PermanentJobError: unreadable file");
    }
    Ok(())
}

#[tokio::test]
async fn skip_locked_gives_each_worker_its_own_job() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let mut ids = std::collections::BTreeSet::new();
    for i in 0..2 {
        ids.insert(
            add(&db.pool, "test.claim", json!({"n": i}), EnqueueOptions::default())
                .await?
                .unwrap_or_default(),
        );
    }
    let mut holder = db.pool.acquire().await?;
    let mut tx = holder.begin().await?;
    let first: i64 = sqlx::query_scalar(
        "select id from job where kind = 'test.claim' and state = 'queued' order by id for update skip locked limit 1",
    )
    .fetch_one(&mut *tx)
    .await?;
    // Must skip the locked row, not wait for it: a regression fails on the timeout instead of hanging.
    let other = tokio::time::timeout(
        Duration::from_secs(10),
        claim(&db.pool, "core", "w2", Some(&only("test.claim"))),
    )
    .await??;
    tx.rollback().await?;
    let other = other.map(|j| j.id).unwrap_or_default();
    assert_ne!(other, first);
    assert_eq!(
        [first, other].into_iter().collect::<std::collections::BTreeSet<_>>(),
        ids
    );
    Ok(())
}

#[tokio::test]
async fn unknown_kinds_and_panics_are_recorded_not_silent() -> R {
    let (db, ctx, _dir) = setup().await?;
    let jid = add(
        &db.pool,
        "test.nobody_handles_this",
        json!({}),
        EnqueueOptions::default(),
    )
    .await?
    .unwrap_or_default();
    run_one(&ctx, "core", Some(&only("test.nobody_handles_this"))).await?;
    let s = state(&db.pool, jid).await?;
    assert!(s.state == "dead" && s.last_error.is_some_and(|e| e.contains("no handler")));
    let jid = add(&db.pool, "test.panics", json!({}), EnqueueOptions::default())
        .await?
        .unwrap_or_default();
    run_one(&ctx, "core", Some(&only("test.panics"))).await?;
    let s = state(&db.pool, jid).await?;
    assert!(
        s.state == "queued"
            && s.last_error
                .is_some_and(|e| e.starts_with("RuntimeError: handler panicked"))
    );
    Ok(())
}

async fn expire(pool: &PgPool, id: i64) -> R {
    sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

async fn ready(pool: &PgPool, id: i64) -> R {
    sqlx::query("update job set run_after = now() where id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn the_reaper_requeues_and_a_late_worker_cannot_finish() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let jid = add(&db.pool, "test.lost_lease", json!({}), EnqueueOptions::default())
        .await?
        .unwrap_or_default();
    let first = claim(&db.pool, "core", "w0", Some(&only("test.lost_lease")))
        .await?
        .ok_or_else(|| anyhow::anyhow!("no job"))?;
    expire(&db.pool, jid).await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    assert_eq!(state(&db.pool, jid).await?.state, "queued");
    ready(&db.pool, jid).await?;
    let second = claim(&db.pool, "core", "w1", Some(&only("test.lost_lease")))
        .await?
        .ok_or_else(|| anyhow::anyhow!("no job"))?;
    assert!(second.id == first.id && first.id == jid);
    assert!(!jobs::complete(&db.pool, &first, "w0", Some(&json!({"from": "w0"}))).await?);
    assert_eq!(
        jobs::fail(&db.pool, &first, &JobError::typed("RuntimeError", "late"), "w0").await?,
        "lost"
    );
    let (st, by): (String, Option<String>) = sqlx::query_as("select state, locked_by from job where id = $1")
        .bind(jid)
        .fetch_one(&db.pool)
        .await?;
    assert!(st == "running" && by.as_deref() == Some("w1"));
    assert!(jobs::complete(&db.pool, &second, "w1", Some(&json!({"from": "w1"}))).await?);
    assert_eq!(state(&db.pool, jid).await?.state, "done");
    Ok(())
}

#[tokio::test]
async fn a_job_that_keeps_killing_its_worker_ends_dead_with_one_item() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    drop(c);
    let jid = add(
        &db.pool,
        "test.crashloop",
        json!({"profile_id": f.profile("alex").to_string()}),
        EnqueueOptions {
            max_attempts: 3,
            ..Default::default()
        },
    )
    .await?
    .unwrap_or_default();
    for i in 0..6 {
        ready(&db.pool, jid).await?;
        if claim(&db.pool, "core", &format!("w{i}"), Some(&only("test.crashloop")))
            .await?
            .is_none()
        {
            break;
        }
        expire(&db.pool, jid).await?; // the worker was OOM-killed: nobody calls fail()
        jobs::reap_expired(&db.pool).await?;
    }
    let s = state(&db.pool, jid).await?;
    assert!(s.state == "dead" && s.attempts == 3);
    assert_eq!(
        s.last_error.as_deref(),
        Some("JobError: lease expired: the worker died mid-job")
    );
    let n: i64 =
        sqlx::query_scalar("select count(*) from review_item where kind = 'job_failed' and payload->>'job_id' = $1")
            .bind(jid.to_string())
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(n, 1);
    Ok(())
}

#[tokio::test]
async fn one_failing_item_does_not_stall_the_reaper() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let opts = || EnqueueOptions {
        max_attempts: 1,
        ..Default::default()
    };
    let a = add(&db.pool, "test.crashloop", json!({"n": "a"}), opts())
        .await?
        .unwrap_or_default();
    let b = add(&db.pool, "test.crashloop", json!({"n": "b"}), opts())
        .await?
        .unwrap_or_default();
    for jid in [a, b] {
        ready(&db.pool, jid).await?;
        claim(&db.pool, "core", "w", Some(&only("test.crashloop"))).await?;
        expire(&db.pool, jid).await?;
    }
    // a database error inside the insert path of a's item (Python monkeypatches create_item)
    let fail_a = format!(
        "create function fail_a() returns trigger language plpgsql as $$ begin \
         if new.payload->>'job_id' = '{a}' then perform 1/0; end if; return new; end $$"
    );
    sqlx::query(sqlx::AssertSqlSafe(fail_a)).execute(&db.pool).await?;
    sqlx::query("create trigger fail_a before insert on review_item for each row execute function fail_a()")
        .execute(&db.pool)
        .await?;
    jobs::reap_expired(&db.pool).await?;
    // a is over as well, and stays `failed` until its item is filed
    assert_eq!(
        (state(&db.pool, a).await?.state, state(&db.pool, b).await?.state),
        ("failed".into(), "dead".into())
    );
    let filed = "select payload->>'job_id' from review_item where kind = 'job_failed' \
                 order by (payload->>'job_id')::bigint";
    let items: Vec<String> = sqlx::query_scalar(filed).fetch_all(&db.pool).await?;
    assert_eq!(items, [b.to_string()]);

    sqlx::query("drop trigger fail_a on review_item")
        .execute(&db.pool)
        .await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    assert_eq!(state(&db.pool, a).await?.state, "dead");
    let items: Vec<String> = sqlx::query_scalar(filed).fetch_all(&db.pool).await?;
    assert_eq!(items, [a.to_string(), b.to_string()]);
    Ok(())
}

/// The files of a job are let go although its item cannot be filed. The pass that files the item asks for the
/// removal once more, and it stays one removal.
#[tokio::test]
async fn a_job_whose_item_is_filed_later_lets_its_files_go_once() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let alex = family(&mut c).await?.profile("alex");
    let jid = add(
        &db.pool,
        "test.item_later",
        json!({"profile_id": alex.to_string(), "blob_sha256": "77".repeat(32)}),
        EnqueueOptions::default(),
    )
    .await?
    .expect("queued");
    let job = claim(&db.pool, "core", "w", Some(&only("test.item_later")))
        .await?
        .expect("claimed");
    refuse_failure_items(&db.pool).await?;
    let removals = "select state from job where kind = $1";
    let kind = ownhealth_core::blobs::REMOVE_UPLOAD_JOB;
    assert_eq!(
        jobs::fail(&db.pool, &job, &JobError::permanent("bad input"), "w").await?,
        "failed"
    );
    let queued: Vec<String> = sqlx::query_scalar(removals).bind(kind).fetch_all(&mut *c).await?;
    assert_eq!(queued, ["queued"]);
    take_failure_items(&db.pool).await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    assert_eq!(state(&db.pool, jid).await?.state, "dead");
    let queued: Vec<String> = sqlx::query_scalar(removals).bind(kind).fetch_all(&mut *c).await?;
    assert_eq!(queued, ["queued"]);
    Ok(())
}

/// A removal that gave up runs again after a day also while its review item cannot be filed. The item is not
/// lost: the next end files it.
#[tokio::test]
async fn a_failed_removal_without_its_item_runs_again_after_a_day() -> R {
    use ownhealth_core::blobs::{REMOVE_UPLOAD_JOB, queue_removal, requeue_dead_upload_removals};
    let (db, _ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    queue_removal(&mut c, f.household_id, f.profile("alex"), &"78".repeat(32)).await?;
    let kind = only(REMOVE_UPLOAD_JOB);
    let gave_up = JobError::permanent("the disk refused");
    let items = "select count(*) from review_item where kind = 'job_failed'";
    refuse_failure_items(&db.pool).await?;
    let job = claim(&db.pool, "core", "w", Some(&kind)).await?.expect("claimed");
    assert_eq!(jobs::fail(&db.pool, &job, &gave_up, "w").await?, "failed");
    assert_eq!(requeue_dead_upload_removals(&mut c, None).await?, 0, "on the same day");
    sqlx::query("update job set finished_at = now() - interval '2 days' where id = $1")
        .bind(job.id)
        .execute(&mut *c)
        .await?;
    // the reaper tried in the meantime, and still cannot file the item
    assert_eq!(jobs::reap_expired(&db.pool).await?, 0);
    assert_eq!(requeue_dead_upload_removals(&mut c, None).await?, 1, "after a day");
    let queued = state(&db.pool, job.id).await?;
    assert_eq!((queued.state.as_str(), queued.attempts), ("queued", 0));

    take_failure_items(&db.pool).await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 0, "it is no ended job now");
    let filed: i64 = sqlx::query_scalar(items).fetch_one(&mut *c).await?;
    assert_eq!(filed, 0);
    let again = claim(&db.pool, "core", "w", Some(&kind)).await?.expect("claimed again");
    assert_eq!(again.id, job.id);
    assert_eq!(jobs::fail(&db.pool, &again, &gave_up, "w").await?, "dead");
    let filed: i64 = sqlx::query_scalar(items).fetch_one(&mut *c).await?;
    assert_eq!(filed, 1);
    Ok(())
}

#[tokio::test]
async fn heartbeat_renews_the_lease() -> R {
    let (db, ctx, _dir) = setup().await?;
    let jid = add(&db.pool, "test.hb", json!({}), EnqueueOptions::default())
        .await?
        .unwrap_or_default();
    let job: Job = claim(&db.pool, "core", &ctx.worker_id, Some(&only("test.hb")))
        .await?
        .ok_or_else(|| anyhow::anyhow!("no job"))?;
    sqlx::query("update job set locked_until = now() + interval '1 second' where id = $1")
        .bind(jid)
        .execute(&db.pool)
        .await?;
    ctx.heartbeat(&job).await?;
    let left: f64 =
        sqlx::query_scalar("select extract(epoch from locked_until - now())::float8 from job where id = $1")
            .bind(jid)
            .fetch_one(&db.pool)
            .await?;
    assert!(left > 290.0, "{left}");
    Ok(())
}

#[tokio::test]
async fn an_apple_health_receipt_survives_a_failed_worker_or_final_lease_expiry() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let kind = "import.apple_health";
    for expired in [false, true] {
        let id = add(
            &db.pool,
            kind,
            json!({}),
            EnqueueOptions {
                max_attempts: 1,
                ..EnqueueOptions::default()
            },
        )
        .await?
        .expect("new job");
        let job = claim(&db.pool, "core", "replacement", Some(&only(kind)))
            .await?
            .expect("claimed");
        assert_eq!(job.id, id);
        let receipt = json!({"document_id": uuid::Uuid::new_v4(), "accepted": 6});
        sqlx::query("update job set result = $2 where id = $1")
            .bind(id)
            .bind(&receipt)
            .execute(&db.pool)
            .await?;
        if expired {
            expire(&db.pool, id).await?;
            assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
        } else {
            let failure = JobError::permanent("staging failed after the previous worker committed");
            assert_eq!(jobs::fail(&db.pool, &job, &failure, "replacement").await?, "done");
        }
        let (state, result, error): (String, Value, Option<String>) =
            sqlx::query_as("select state, result, last_error from job where id = $1")
                .bind(id)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!((state.as_str(), result, error), ("done", receipt, None));
    }
    Ok(())
}

/// A wait recorded late in a long import transaction starts its hour when it is recorded, not when
/// the transaction began (PostgreSQL's `now()`).
#[tokio::test]
async fn a_partition_wait_starts_its_delay_when_it_is_recorded() -> R {
    let (db, ctx, _dir) = setup().await?;
    let id = add(&db.pool, "test.wait", json!({}), EnqueueOptions::default())
        .await?
        .expect("queued");
    let job = claim(&db.pool, "core", &ctx.worker_id, Some(&only("test.wait")))
        .await?
        .expect("claimed");
    assert_eq!(job.id, id);
    let mut tx = db.pool.begin().await?;
    let began: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    sqlx::query("select pg_sleep(1.5)").execute(&mut *tx).await?;
    let wait = JobError {
        waits: true,
        ..JobError::typed("PartitionPendingError", "the import runs again in an hour")
    };
    ctx.record_wait(&mut tx, &job, &wait).await?;
    tx.commit().await?;
    let (state, run_after): (String, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as("select state, run_after from job where id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(state, "queued");
    let delay = (run_after - began).num_milliseconds();
    assert!(
        delay >= (jobs::WAIT_SECONDS * 1000.0) as i64 + 1_000,
        "the wait started at the transaction's start: {delay} ms"
    );
    Ok(())
}

/// An import that waited too long for space can record its end in its own transaction, where its item is not filed. The
/// report of the same error comes right after it and files the item, so nobody waits for the next pass to learn of it.
#[tokio::test]
async fn an_end_recorded_inside_an_import_files_its_item_with_the_report() -> R {
    let (db, ctx, _dir) = setup().await?;
    let id = add(&db.pool, "import.pdf", json!({}), EnqueueOptions::default())
        .await?
        .expect("queued");
    sqlx::query("update job set created_at = now() - make_interval(days => $2 + 1) where id = $1")
        .bind(id)
        .bind(jobs::STORAGE_WAIT_DAYS)
        .execute(&db.pool)
        .await?;
    let job = claim(&db.pool, "core", &ctx.worker_id, Some(&only("import.pdf")))
        .await?
        .expect("claimed");
    let full = JobError {
        waits: true,
        ..JobError::typed(jobs::STORAGE_FULL, "not enough free space for document storage")
    };
    let mut import = db.pool.begin().await?;
    ctx.record_wait(&mut import, &job, &full).await?;
    import.commit().await?;
    let items = "select count(*) from review_item where kind = 'job_failed'";
    let filed: i64 = sqlx::query_scalar(items).fetch_one(&db.pool).await?;
    assert_eq!((state(&db.pool, id).await?.state.as_str(), filed), ("failed", 0));
    assert_eq!(jobs::fail(&db.pool, &job, &full, &ctx.worker_id).await?, "lost");
    let filed: i64 = sqlx::query_scalar(items).fetch_one(&db.pool).await?;
    assert_eq!((state(&db.pool, id).await?.state.as_str(), filed), ("dead", 1));
    Ok(())
}

/// A dead job keeps its dedupe key: a kind that waits after a dead run before queueing another (the
/// imaging rebuild's cooldown) finds that run by its key.
#[tokio::test]
async fn a_dead_job_keeps_its_dedupe_key() -> R {
    let (db, ctx, _dir) = setup().await?;
    let jid = add(
        &db.pool,
        "test.bad_input",
        json!({}),
        EnqueueOptions::dedupe("test.cooldown:x"),
    )
    .await?
    .unwrap_or_default();
    run_one(&ctx, "core", Some(&only("test.bad_input"))).await?;
    assert_eq!(state(&db.pool, jid).await?.state, "dead");
    let key: Option<String> = sqlx::query_scalar("select dedupe_key from job where id = $1")
        .bind(jid)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(key.as_deref(), Some("test.cooldown:x"));
    Ok(())
}

/// A job whose death cannot be recorded stays expired for the next pass, and the jobs after it are
/// still reaped in this one.
#[tokio::test]
async fn a_job_the_reaper_cannot_record_does_not_stop_the_jobs_after_it() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let opts = || EnqueueOptions {
        max_attempts: 1,
        ..Default::default()
    };
    let a = add(&db.pool, "test.crashloop", json!({"n": "a"}), opts())
        .await?
        .unwrap_or_default();
    let b = add(&db.pool, "test.crashloop", json!({"n": "b"}), opts())
        .await?
        .unwrap_or_default();
    for jid in [a, b] {
        ready(&db.pool, jid).await?;
        claim(&db.pool, "core", "w", Some(&only("test.crashloop"))).await?;
        expire(&db.pool, jid).await?;
    }
    // the update that ends a fails, so its record_failure returns an error
    let fail_a = format!(
        "create function fail_dead_a() returns trigger language plpgsql as $$ begin \
         if new.id = {a} and new.state in ('dead', 'failed') then perform 1/0; end if; return new; end $$"
    );
    sqlx::query(sqlx::AssertSqlSafe(fail_a)).execute(&db.pool).await?;
    sqlx::query("create trigger fail_dead_a before update on job for each row execute function fail_dead_a()")
        .execute(&db.pool)
        .await?;
    let reaped = jobs::reap_expired(&db.pool).await?;
    assert_eq!(reaped, 1);
    assert_eq!(
        (state(&db.pool, a).await?.state, state(&db.pool, b).await?.state),
        ("running".into(), "dead".into())
    );
    Ok(())
}

/// When enqueueing a dead job's file removals fails, the job keeps its original terminal failure
/// instead of rolling back to `running` (where lease expiry would requeue and rerun the handler),
/// and never commits `dead` until its removals are durably queued.
#[tokio::test]
async fn a_removal_enqueue_failure_keeps_the_terminal_error_and_does_not_rerun_the_handler() -> R {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    register_handler("test.perm_with_blob", |_ctx, _job| {
        RUNS.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(JobError::permanent("malformed fhir bundle")) })
    });
    RUNS.store(0, Ordering::SeqCst);

    let (db, ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    drop(c);
    let alex = f.profile("alex");
    let sha = "ab".repeat(32);

    // 1. Permanent handler failure while removal enqueueing is blocked by a transient DB error.
    let jid = add(
        &db.pool,
        "test.perm_with_blob",
        json!({"profile_id": alex.to_string(), "blob_sha256": sha}),
        EnqueueOptions {
            dedupe_key: Some("test.perm:1"),
            max_attempts: 5,
            ..Default::default()
        },
    )
    .await?
    .expect("queued");

    let fail_removal = format!(
        "create function fail_removal() returns trigger language plpgsql as $$ begin \
         if new.kind = '{}' then perform 1/0; end if; return new; end $$",
        ownhealth_core::blobs::REMOVE_UPLOAD_JOB
    );
    sqlx::query(sqlx::AssertSqlSafe(fail_removal)).execute(&db.pool).await?;
    sqlx::query("create trigger fail_removal before insert on job for each row execute function fail_removal()")
        .execute(&db.pool)
        .await?;

    assert!(
        run_one(&ctx, "core", Some(&only("test.perm_with_blob")))
            .await?
            .is_some()
    );
    assert_eq!(RUNS.load(Ordering::SeqCst), 1);

    let s = state(&db.pool, jid).await?;
    assert_eq!(s.state, "failed");
    assert_eq!(s.attempts, 1);
    assert_eq!(
        s.last_error.as_deref(),
        Some("PermanentJobError: malformed fhir bundle")
    );

    // While the removal enqueue still fails, the reaper cannot re-queue or drop the removal,
    // and no worker can claim or rerun the handler.
    assert_eq!(jobs::reap_expired(&db.pool).await?, 0);
    assert!(
        run_one(&ctx, "core", Some(&only("test.perm_with_blob")))
            .await?
            .is_none()
    );
    assert_eq!(RUNS.load(Ordering::SeqCst), 1);
    assert_eq!(state(&db.pool, jid).await?.state, "failed");
    let removals: i64 = sqlx::query_scalar("select count(*) from job where kind = $1")
        .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(removals, 0);
    // the job has ended for the person: its job_failed item is filed already, once
    let items = || async {
        sqlx::query_scalar::<_, i64>(
            "select count(*) from review_item where kind = 'job_failed' and payload->>'job_id' = $1",
        )
        .bind(jid.to_string())
        .fetch_one(&db.pool)
        .await
    };
    assert_eq!(items().await?, 1);

    // Once the transient failure clears, the maintenance pass queues the removal and finalizes to dead.
    sqlx::query("drop trigger fail_removal on job")
        .execute(&db.pool)
        .await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    let s = state(&db.pool, jid).await?;
    assert_eq!(s.state, "dead");
    assert_eq!(s.attempts, 1);
    assert_eq!(
        s.last_error.as_deref(),
        Some("PermanentJobError: malformed fhir bundle")
    );
    let key: Option<String> = sqlx::query_scalar("select dedupe_key from job where id = $1")
        .bind(jid)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(key.as_deref(), Some("test.perm:1"));
    let removals: i64 =
        sqlx::query_scalar("select count(*) from job where kind = $1 and state = 'queued' and payload->>'blob' = $2")
            .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
            .bind(&sha)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(removals, 1);
    let item_err: String = sqlx::query_scalar(
        "select payload->>'error' from review_item where kind = 'job_failed' and payload->>'job_id' = $1",
    )
    .bind(jid.to_string())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(item_err, "PermanentJobError: malformed fhir bundle");
    assert_eq!(items().await?, 1, "finalizing files no second job_failed item");
    assert_eq!(RUNS.load(Ordering::SeqCst), 1);

    // 2. Final-attempt lease expiry (Guard::Expired) also defers to `failed` and finalizes on retry.
    let sha2 = "cd".repeat(32);
    let jid2 = add(
        &db.pool,
        "test.crashloop",
        json!({"profile_id": alex.to_string(), "blob_sha256": sha2}),
        EnqueueOptions {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .await?
    .expect("queued");
    claim(&db.pool, "core", "w", Some(&only("test.crashloop"))).await?;
    expire(&db.pool, jid2).await?;
    sqlx::query("create trigger fail_removal before insert on job for each row execute function fail_removal()")
        .execute(&db.pool)
        .await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    let s2 = state(&db.pool, jid2).await?;
    assert_eq!(s2.state, "failed");
    assert_eq!(
        s2.last_error.as_deref(),
        Some("JobError: lease expired: the worker died mid-job")
    );
    sqlx::query("drop trigger fail_removal on job")
        .execute(&db.pool)
        .await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    let s2 = state(&db.pool, jid2).await?;
    assert_eq!(s2.state, "dead");
    let removals2: i64 =
        sqlx::query_scalar("select count(*) from job where kind = $1 and state = 'queued' and payload->>'blob' = $2")
            .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
            .bind(&sha2)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(removals2, 1);
    Ok(())
}

/// A locked removal job row does not stall `finalize_failed_jobs`: the busy import stays `failed`,
/// other failed imports still finalize in the same pass, and the busy import finalizes on a later
/// pass once the lock is released.
#[tokio::test]
async fn a_busy_removal_row_does_not_stall_finalizing_failed_jobs() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let hh = f.household_id;
    let sha_busy = "11".repeat(32);
    let sha_free = "22".repeat(32);
    // Queue an existing removal for sha_busy so finalize_failed_jobs hits its ON CONFLICT row lock.
    ownhealth_core::blobs::queue_removal(&mut c, hh, alex, &sha_busy).await?;
    drop(c);

    let fail_removal = format!(
        "create function fail_removal_busy() returns trigger language plpgsql as $$ begin \
         if new.kind = '{}' then perform 1/0; end if; return new; end $$",
        ownhealth_core::blobs::REMOVE_UPLOAD_JOB
    );
    sqlx::query(sqlx::AssertSqlSafe(fail_removal)).execute(&db.pool).await?;
    sqlx::query(
        "create trigger fail_removal_busy before insert on job for each row execute function fail_removal_busy()",
    )
    .execute(&db.pool)
    .await?;

    let opts = || EnqueueOptions {
        max_attempts: 1,
        ..Default::default()
    };
    let busy_jid = add(
        &db.pool,
        "test.busy_finalize",
        json!({"profile_id": alex.to_string(), "blob_sha256": sha_busy}),
        opts(),
    )
    .await?
    .expect("queued");
    let free_jid = add(
        &db.pool,
        "test.busy_finalize",
        json!({"profile_id": alex.to_string(), "blob_sha256": sha_free}),
        opts(),
    )
    .await?
    .expect("queued");
    for jid in [busy_jid, free_jid] {
        let job = claim(&db.pool, "core", "w", Some(&only("test.busy_finalize")))
            .await?
            .expect("claimed");
        assert_eq!(job.id, jid);
        assert_eq!(
            jobs::fail(&db.pool, &job, &JobError::permanent("bad input"), "w").await?,
            "failed"
        );
    }
    sqlx::query("drop trigger fail_removal_busy on job")
        .execute(&db.pool)
        .await?;

    // Hold the row lock on sha_busy's queued removal in another transaction.
    let removal_key = format!("{}:{alex}:{sha_busy}", ownhealth_core::blobs::REMOVE_UPLOAD_JOB);
    let mut holder_tx = db.pool.begin().await?;
    let locked_id: Option<i64> =
        sqlx::query_scalar("select id from job where dedupe_key = $1 and state = 'queued' for update")
            .bind(&removal_key)
            .fetch_optional(&mut *holder_tx)
            .await?;
    assert!(locked_id.is_some(), "expected existing removal job to lock");

    let started = std::time::Instant::now();
    let reaped = tokio::time::timeout(std::time::Duration::from_secs(5), jobs::reap_expired(&db.pool))
        .await
        .map_err(|_| anyhow::anyhow!("reaper pass stalled on busy removal row for >5s"))??;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "reaper pass stalled on busy removal row for {elapsed:?}"
    );
    assert_eq!(reaped, 1, "free job should finalize while busy job is skipped");
    assert_eq!(state(&db.pool, busy_jid).await?.state, "failed");
    assert_eq!(state(&db.pool, free_jid).await?.state, "dead");

    // Release the lock; the next pass finalizes the busy import.
    holder_tx.rollback().await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    assert_eq!(state(&db.pool, busy_jid).await?.state, "dead");
    Ok(())
}

/// When both removal enqueueing and `job_failed` review-item insertion fail at failure time,
/// finalizing the `failed` job files exactly one `job_failed` review item from its stored
/// `last_error` without rerunning the handler; when an item is already present, finalizing files
/// none.
#[tokio::test]
async fn finalizing_a_failed_job_files_a_missing_review_item_once() -> R {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    register_handler("test.perm_missing_item", |_ctx, _job| {
        RUNS.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(JobError::permanent("corrupt archive")) })
    });
    RUNS.store(0, Ordering::SeqCst);

    let (db, ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    drop(c);
    let alex = f.profile("alex");

    let fail_removal = format!(
        "create function fail_removal_item() returns trigger language plpgsql as $$ begin \
         if new.kind = '{}' then perform 1/0; end if; return new; end $$",
        ownhealth_core::blobs::REMOVE_UPLOAD_JOB
    );
    sqlx::query(sqlx::AssertSqlSafe(fail_removal)).execute(&db.pool).await?;
    sqlx::query(
        "create trigger fail_removal_item before insert on job for each row execute function fail_removal_item()",
    )
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "create function fail_review_insert() returns trigger language plpgsql as $$ begin \
         if new.kind = 'job_failed' then perform 1/0; end if; return new; end $$",
    )
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "create trigger fail_review_insert before insert on review_item for each row execute function fail_review_insert()",
    )
    .execute(&db.pool)
    .await?;

    // Case 1: both removal enqueue and review item insert fail at failure time.
    let jid_missing = add(
        &db.pool,
        "test.perm_missing_item",
        json!({"profile_id": alex.to_string(), "blob_sha256": "33".repeat(32)}),
        EnqueueOptions {
            max_attempts: 3,
            ..Default::default()
        },
    )
    .await?
    .expect("queued");
    assert!(
        run_one(&ctx, "core", Some(&only("test.perm_missing_item")))
            .await?
            .is_some()
    );
    assert_eq!(RUNS.load(Ordering::SeqCst), 1);
    assert_eq!(state(&db.pool, jid_missing).await?.state, "failed");

    let item_count = |jid: i64| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from review_item where kind = 'job_failed' and payload->>'job_id' = $1",
            )
            .bind(jid.to_string())
            .fetch_one(&pool)
            .await
        }
    };
    assert_eq!(item_count(jid_missing).await?, 0);

    // Case 2: only removal enqueue fails; review item insert succeeds at failure time.
    sqlx::query("drop trigger fail_review_insert on review_item")
        .execute(&db.pool)
        .await?;
    let jid_present = add(
        &db.pool,
        "test.perm_missing_item",
        json!({"profile_id": alex.to_string(), "blob_sha256": "44".repeat(32)}),
        EnqueueOptions {
            max_attempts: 3,
            ..Default::default()
        },
    )
    .await?
    .expect("queued");
    assert!(
        run_one(&ctx, "core", Some(&only("test.perm_missing_item")))
            .await?
            .is_some()
    );
    assert_eq!(RUNS.load(Ordering::SeqCst), 2);
    assert_eq!(state(&db.pool, jid_present).await?.state, "failed");
    assert_eq!(item_count(jid_present).await?, 1);

    // Clear the removal failure and finalize both jobs.
    sqlx::query("drop trigger fail_removal_item on job")
        .execute(&db.pool)
        .await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 2);
    assert_eq!(state(&db.pool, jid_missing).await?.state, "dead");
    assert_eq!(state(&db.pool, jid_present).await?.state, "dead");
    assert_eq!(
        RUNS.load(Ordering::SeqCst),
        2,
        "handler must stay terminal and never rerun"
    );

    assert_eq!(
        item_count(jid_missing).await?,
        1,
        "missing review item filed on finalize"
    );
    assert_eq!(item_count(jid_present).await?, 1, "existing review item not duplicated");
    let err_text: String = sqlx::query_scalar(
        "select payload->>'error' from review_item where kind = 'job_failed' and payload->>'job_id' = $1",
    )
    .bind(jid_missing.to_string())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(err_text, "PermanentJobError: corrupt archive");
    Ok(())
}

/// A locked removal job row does not stall `reap_expired` when reaping an expired final-attempt
/// job: `record_failure` times out on the removal lock, transitions the job to `failed`, and a
/// later pass finalizes it to `dead` with its removal queued and exactly one `job_failed` item.
#[tokio::test]
async fn a_busy_removal_row_does_not_stall_reaping_an_expired_job() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let hh = f.household_id;
    let sha = "55".repeat(32);
    ownhealth_core::blobs::queue_removal(&mut c, hh, alex, &sha).await?;
    drop(c);

    let jid = add(
        &db.pool,
        "test.expired_busy_removal",
        json!({"profile_id": alex.to_string(), "blob_sha256": sha}),
        EnqueueOptions {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .await?
    .expect("queued");
    let job = claim(&db.pool, "core", "w", Some(&only("test.expired_busy_removal")))
        .await?
        .expect("claimed");
    assert_eq!(job.id, jid);
    expire(&db.pool, jid).await?;

    // Hold the row lock on the queued removal in another transaction.
    let removal_key = format!("{}:{alex}:{sha}", ownhealth_core::blobs::REMOVE_UPLOAD_JOB);
    let mut holder_tx = db.pool.begin().await?;
    let locked_id: Option<i64> =
        sqlx::query_scalar("select id from job where dedupe_key = $1 and state = 'queued' for update")
            .bind(&removal_key)
            .fetch_optional(&mut *holder_tx)
            .await?;
    assert!(locked_id.is_some(), "expected existing removal job to lock");

    let reaped = tokio::time::timeout(std::time::Duration::from_secs(5), jobs::reap_expired(&db.pool))
        .await
        .map_err(|_| anyhow::anyhow!("reap_expired stalled on busy removal row for >5s"))??;
    assert_eq!(reaped, 1);
    assert_eq!(state(&db.pool, jid).await?.state, "failed");

    // Release the lock; the next pass finalizes the job to dead with its removal and one item.
    holder_tx.rollback().await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    assert_eq!(state(&db.pool, jid).await?.state, "dead");
    let removals: i64 =
        sqlx::query_scalar("select count(*) from job where kind = $1 and state = 'queued' and payload->>'blob' = $2")
            .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
            .bind(&sha)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(removals, 1);
    let items: i64 =
        sqlx::query_scalar("select count(*) from review_item where kind = 'job_failed' and payload->>'job_id' = $1")
            .bind(jid.to_string())
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(items, 1);
    Ok(())
}

/// A saved import whose file removal cannot be queued stays running with its answer, and the next pass over the
/// expired leases ends it as done, with its removal and no `job_failed` item.
#[tokio::test]
async fn a_saved_import_whose_removal_is_busy_ends_on_the_next_pass() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let removal = ownhealth_core::blobs::REMOVE_UPLOAD_JOB;
    for (kind, byte) in [
        ("import.fhir_bundle", "a1"),
        ("import.ccda", "a2"),
        ("import.apple_health", "a3"),
        ("import.garmin_zip", "a4"),
        ("import.cgm_csv", "a5"),
        ("import.gadgetbridge", "a6"),
        ("import.fit", "a7"),
    ] {
        let sha = byte.repeat(32);
        ownhealth_core::blobs::queue_removal(&mut c, f.household_id, alex, &sha).await?;
        let id = add(
            &db.pool,
            kind,
            json!({"profile_id": alex.to_string(), "blob_sha256": sha}),
            EnqueueOptions {
                max_attempts: 1,
                ..Default::default()
            },
        )
        .await?
        .expect("queued");
        claim(&db.pool, "core", "w", Some(&only(kind))).await?.expect("claimed");
        let saved = json!({"document_id": uuid::Uuid::new_v4(), "garmin": {"files_imported": 1}});
        sqlx::query("update job set result = $2 where id = $1")
            .bind(id)
            .bind(&saved)
            .execute(&db.pool)
            .await?;
        expire(&db.pool, id).await?;

        let mut holder = db.pool.begin().await?;
        let held: Option<i64> = sqlx::query_scalar(
            "select id from job where kind = $1 and payload->>'blob' = $2 and state = 'queued' for update",
        )
        .bind(removal)
        .bind(&sha)
        .fetch_optional(&mut *holder)
        .await?;
        assert!(held.is_some(), "{kind}: no removal to hold");
        assert_eq!(jobs::reap_expired(&db.pool).await?, 0, "{kind}");
        let waits = state(&db.pool, id).await?;
        assert_eq!((waits.state.as_str(), waits.result.as_ref()), ("running", Some(&saved)));

        holder.rollback().await?;
        assert_eq!(jobs::reap_expired(&db.pool).await?, 1, "{kind}");
        let ended = state(&db.pool, id).await?;
        assert_eq!((ended.state.as_str(), ended.result.as_ref()), ("done", Some(&saved)));
        let (removals, items): (i64, i64) = sqlx::query_as(
            "select count(*) filter (where kind = $1 and state = 'queued' and payload->>'blob' = $2), \
             (select count(*) from review_item where kind = 'job_failed') from job",
        )
        .bind(removal)
        .bind(&sha)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!((removals, items), (1, 0), "{kind}");
    }
    Ok(())
}

/// Which jobs let their file go when their worker marks them done: a FHIR, C-CDA or Apple Health import that names its
/// document and has not done it yet. One without a document ends as before. No other kind does it there, and neither
/// does a worker that has lost the job.
#[tokio::test]
async fn only_a_record_import_lets_its_file_go_at_its_usual_end() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    for (kind, byte, document, released, worker, expected) in [
        ("import.fhir_bundle", "b1", true, false, "w", 1),
        ("import.ccda", "b2", true, false, "w", 1),
        ("import.apple_health", "b3", true, false, "w", 1),
        ("import.fhir_bundle", "b4", true, true, "w", 0),
        ("import.fhir_bundle", "b8", false, false, "w", 0),
        ("import.fhir_bundle", "b5", true, false, "late", 0),
        ("import.cgm_csv", "b6", true, false, "w", 0),
        ("import.garmin_zip", "b7", true, false, "w", 0),
    ] {
        let case = format!("{kind}, document {document}, released {released}, worker {worker}");
        let sha = byte.repeat(32);
        let payload = json!({"profile_id": f.profile("alex").to_string(), "blob_sha256": sha});
        let id = add(&db.pool, kind, payload, EnqueueOptions::default())
            .await?
            .expect("queued");
        let job = claim(&db.pool, "core", "w", Some(&only(kind))).await?.expect("claimed");
        assert_eq!(job.id, id, "{case}");
        if released {
            sqlx::query("update job set payload = payload || '{\"upload_released\": true}' where id = $1")
                .bind(id)
                .execute(&mut *c)
                .await?;
        }
        let result = if document {
            json!({"document_id": uuid::Uuid::new_v4(), "accepted": 1})
        } else {
            json!({"accepted": 0})
        };
        let ended = jobs::complete(&db.pool, &job, worker, Some(&result)).await?;
        assert_eq!(ended, worker == "w", "{case}");
        let removals: i64 = sqlx::query_scalar(
            "select count(*) from job where kind = $1 and state = 'queued' and payload->>'blob' = $2",
        )
        .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
        .bind(&sha)
        .fetch_one(&mut *c)
        .await?;
        assert_eq!(removals, expected, "{case}");
    }
    Ok(())
}

/// If filing the `job_failed` review item fails again during `finalize_failed_jobs`, finalize rolls
/// back and keeps the job in `failed` with zero items instead of committing `dead` without an item;
/// once the item insert succeeds, a later pass transitions it to `dead` with exactly one item.
#[tokio::test]
async fn finalize_stays_failed_when_job_failed_item_insert_fails() -> R {
    let (db, _ctx, _dir) = setup().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    drop(c);
    let alex = f.profile("alex");
    let sha = "66".repeat(32);

    let fail_removal = format!(
        "create function fail_removal_b() returns trigger language plpgsql as $$ begin \
         if new.kind = '{}' then perform 1/0; end if; return new; end $$",
        ownhealth_core::blobs::REMOVE_UPLOAD_JOB
    );
    sqlx::query(sqlx::AssertSqlSafe(fail_removal)).execute(&db.pool).await?;
    sqlx::query("create trigger fail_removal_b before insert on job for each row execute function fail_removal_b()")
        .execute(&db.pool)
        .await?;
    sqlx::query(
        "create function fail_review_insert_b() returns trigger language plpgsql as $$ begin \
         if new.kind = 'job_failed' then perform 1/0; end if; return new; end $$",
    )
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "create trigger fail_review_insert_b before insert on review_item for each row execute function fail_review_insert_b()",
    )
    .execute(&db.pool)
    .await?;

    let jid = add(
        &db.pool,
        "test.finalize_item_fail",
        json!({"profile_id": alex.to_string(), "blob_sha256": sha}),
        EnqueueOptions {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .await?
    .expect("queued");
    let job = claim(&db.pool, "core", "w", Some(&only("test.finalize_item_fail")))
        .await?
        .expect("claimed");
    assert_eq!(job.id, jid);
    assert_eq!(
        jobs::fail(&db.pool, &job, &JobError::permanent("broken payload"), "w").await?,
        "failed"
    );

    let item_count = || async {
        sqlx::query_scalar::<_, i64>(
            "select count(*) from review_item where kind = 'job_failed' and payload->>'job_id' = $1",
        )
        .bind(jid.to_string())
        .fetch_one(&db.pool)
        .await
    };
    assert_eq!(state(&db.pool, jid).await?.state, "failed");
    assert_eq!(item_count().await?, 0);

    // Drop only the removal trigger; item insert still fails, so finalize must roll back and stay failed.
    sqlx::query("drop trigger fail_removal_b on job")
        .execute(&db.pool)
        .await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 0);
    assert_eq!(state(&db.pool, jid).await?.state, "failed");
    assert_eq!(item_count().await?, 0);

    // Drop the item trigger; the next pass transitions to dead with exactly one item.
    sqlx::query("drop trigger fail_review_insert_b on review_item")
        .execute(&db.pool)
        .await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    assert_eq!(state(&db.pool, jid).await?.state, "dead");
    assert_eq!(item_count().await?, 1);
    Ok(())
}

/// A document of Alex's and an extraction run of it.
async fn a_run(pool: &PgPool, ctx: &JobContext) -> anyhow::Result<(uuid::Uuid, uuid::Uuid)> {
    let mut tx = pool.begin().await?;
    let f = family(&mut tx).await?;
    let (doc, _) = lab_document(&mut tx, &ctx.blobs, &f, "alex").await?;
    let run = ownhealth_core::review::create_extraction_run(&mut tx, doc, "rules", "1", b"t", None, None).await?;
    tx.commit().await?;
    Ok((doc, run))
}

/// Puts the job on the run as `worker`, as an import does last.
async fn record(pool: &PgPool, run: Option<uuid::Uuid>, job: i64, worker: &str) -> ownhealth_core::Result<()> {
    let mut tx = pool.begin().await?;
    ownhealth_core::review::record_run_job(&mut tx, run, job, worker).await?;
    tx.commit().await?;
    Ok(())
}

/// A run gets its job only from the worker that holds the job. An ended lease changes nothing until somebody else takes
/// the job, and a heartbeat that has not committed yet neither stops the worker nor makes it wait.
#[tokio::test]
async fn only_the_worker_that_holds_a_job_stores_a_run_of_it() -> R {
    let (db, ctx, _dir) = setup().await?;
    let (_, run) = a_run(&db.pool, &ctx).await?;
    let run = Some(run);
    let jid = add(&db.pool, "test.run", json!({}), EnqueueOptions::default())
        .await?
        .expect("queued");
    assert!(record(&db.pool, run, jid, "w0").await.is_err(), "nobody has the job");
    claim(&db.pool, "core", "w0", Some(&only("test.run")))
        .await?
        .expect("claimed");
    expire(&db.pool, jid).await?;
    record(&db.pool, run, jid, "w0").await?;
    let named: Option<i64> = sqlx::query_scalar("select job_id from extraction_run where id = $1")
        .bind(run)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(named, Some(jid));
    assert!(record(&db.pool, run, jid, "w1").await.is_err(), "another worker");

    let mut heartbeat = db.pool.begin().await?;
    sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
        .bind(jid)
        .execute(&mut *heartbeat)
        .await?;
    let beside = tokio::time::timeout(Duration::from_secs(5), record(&db.pool, run, jid, "w0")).await;
    heartbeat.commit().await?;
    assert!(matches!(beside, Ok(Ok(()))), "beside a heartbeat: {beside:?}");

    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    assert!(record(&db.pool, run, jid, "w0").await.is_err(), "the job waits again");
    ready(&db.pool, jid).await?;
    let second = claim(&db.pool, "core", "w1", Some(&only("test.run")))
        .await?
        .expect("claimed again");
    for made in [run, None] {
        let error = record(&db.pool, made, jid, "w0")
            .await
            .expect_err("the job has another worker");
        let error = JobError::from(error);
        assert!(!error.permanent && !error.waits, "{error}");
        record(&db.pool, made, jid, "w1").await?;
    }
    assert!(jobs::complete(&db.pool, &second, "w1", None).await?);
    assert!(record(&db.pool, run, jid, "w1").await.is_err(), "the job has ended");
    Ok(())
}

/// How long a pass of the reaper may take in these tests while somebody holds a row that it asks for.
const PASS: Duration = Duration::from_secs(10);

/// The state of job `id`, and how many `job_failed` items it has.
async fn end_of(pool: &PgPool, id: i64) -> anyhow::Result<(String, i64)> {
    Ok(sqlx::query_as(
        "select state, (select count(*) from review_item where kind = 'job_failed' and payload->>'job_id' = $1::text) \
         from job where id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

/// An import can outlive its lease by minutes and holds its document all that time. The pass that ends its job goes on
/// to the expired job behind it. A later pass, once the document is free, tells one time that the import failed, or
/// ends the job as done when the import was saved after all.
#[tokio::test]
async fn a_held_document_does_not_stop_the_pass_that_ends_its_job() -> R {
    for (saved, end) in [(false, ("dead", 1)), (true, ("done", 0))] {
        let (db, ctx, _dir) = setup().await?;
        let (doc, _) = a_run(&db.pool, &ctx).await?;
        let mut ids = Vec::new();
        for (kind, payload) in [
            ("import.fhir_bundle", json!({"document_id": doc.to_string()})),
            ("test.behind", json!({})),
        ] {
            let once = EnqueueOptions {
                max_attempts: 1,
                ..Default::default()
            };
            let id = add(&db.pool, kind, payload, once).await?.expect("queued");
            claim(&db.pool, "core", "w0", Some(&only(kind)))
                .await?
                .expect("claimed");
            expire(&db.pool, id).await?;
            ids.push(id);
        }
        let (held, behind) = (ids[0], ids[1]);

        let mut import = db.pool.begin().await?;
        sqlx::query("select id from document where id = $1 for update")
            .bind(doc)
            .execute(&mut *import)
            .await?;
        let pass = tokio::time::timeout(PASS, jobs::reap_expired(&db.pool)).await;
        assert!(
            matches!(pass, Ok(Ok(2))),
            "saved {saved}: the pass waited for the document: {pass:?}"
        );
        assert_eq!(
            end_of(&db.pool, behind).await?,
            ("dead".to_string(), 1),
            "saved {saved}"
        );
        assert_eq!(
            end_of(&db.pool, held).await?,
            ("failed".to_string(), 0),
            "saved {saved}"
        );

        if saved {
            sqlx::query("update job set result = $2 where id = $1")
                .bind(held)
                .bind(json!({"document_id": doc.to_string()}))
                .execute(&mut *import)
                .await?;
            import.commit().await?;
        } else {
            import.rollback().await?;
        }
        for (pass, ended) in [("the next pass", 1), ("the one after it", 0)] {
            assert_eq!(jobs::reap_expired(&db.pool).await?, ended, "saved {saved}, {pass}");
            let (state, items) = end_of(&db.pool, held).await?;
            assert_eq!((state.as_str(), items), end, "saved {saved}, {pass}");
        }
    }
    Ok(())
}

/// The reaper ends a job for good while its late worker holds the document, so each pass waits a moment for that worker
/// before it can file the `job_failed` item. The late worker must not wait for the reaper in turn: the database would
/// end one of the two, and the job would be dead with no item.
#[tokio::test]
async fn a_late_import_does_not_cost_a_dead_job_its_item() -> R {
    let (db, ctx, _dir) = setup().await?;
    let (doc, run) = a_run(&db.pool, &ctx).await?;
    let once = EnqueueOptions {
        max_attempts: 1,
        ..Default::default()
    };
    let jid = add(&db.pool, "test.late", json!({"document_id": doc.to_string()}), once)
        .await?
        .expect("queued");
    claim(&db.pool, "core", "w0", Some(&only("test.late")))
        .await?
        .expect("claimed");
    expire(&db.pool, jid).await?;

    let mut import = db.pool.begin().await?;
    sqlx::query("select id from document where id = $1 for update")
        .bind(doc)
        .execute(&mut *import)
        .await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *import)
        .await?;
    let pool = db.pool.clone();
    // pass after pass, so that one of them waits whenever this test looks
    let reaper = tokio::spawn(async move {
        loop {
            jobs::reap_expired(&pool).await?;
            if state(&pool, jid).await?.state == "dead" {
                return anyhow::Ok(());
            }
        }
    });
    let mut waits = false;
    for _ in 0..2000 {
        waits = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
        )
        .bind(holder)
        .fetch_one(&db.pool)
        .await?;
        if waits {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let late = ownhealth_core::review::record_run_job(&mut import, Some(run), jid, "w0").await;
    import.rollback().await?;
    tokio::time::timeout(PASS, reaper).await???;
    assert!(waits, "the reaper did not wait for the document");
    let items: i64 =
        sqlx::query_scalar("select count(*) from review_item where kind = 'job_failed' and payload->>'job_id' = $1")
            .bind(jid.to_string())
            .fetch_one(&db.pool)
            .await?;
    assert_eq!((state(&db.pool, jid).await?.state.as_str(), items), ("dead", 1));
    assert!(late.is_err(), "the late import kept a job that ended");
    Ok(())
}

// ---------------------------------------------------------------- a full disk ----

const WAITS_FOR_SPACE: &str = "StorageFullError: not enough free space for document storage. \
                               The job runs again by itself and finishes once there is space";

/// Marks a queued job as one that last waited for space, due now.
async fn waited_for_space(pool: &PgPool, id: i64) -> R {
    sqlx::query("update job set last_error = $2, run_after = now() where id = $1")
        .bind(id)
        .bind(WAITS_FOR_SPACE)
        .execute(pool)
        .await?;
    Ok(())
}

async fn no_space_when(pool: &PgPool, condition: &str) -> R {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "create or replace function no_space() returns trigger language plpgsql as $$ begin \
         if {condition} then raise exception 'x' using errcode = 'disk_full'; end if; return new; end $$; \
         create trigger no_space before update on job for each row execute function no_space()"
    )))
    .execute(pool)
    .await?;
    Ok(())
}

/// ENOSPC, EDQUOT and PostgreSQL's 53100 each make the job wait, by their type, whether or not the write
/// named its disk. The same words in another error are a failure like any other.
#[tokio::test]
async fn each_error_of_a_full_disk_makes_the_job_wait_and_words_alone_do_not() -> R {
    use ownhealth_core::storage::Volume;

    fn full(code: i32) -> JobError {
        let error = Volume::Temporary.tag(std::io::Error::from_raw_os_error(code));
        ownhealth_core::Error::Io(error).into()
    }
    fn raw(code: i32) -> JobError {
        ownhealth_core::Error::Io(std::io::Error::from_raw_os_error(code)).into()
    }
    register_handler("test.raw_enospc", |_ctx, _job| {
        Box::pin(async { Err(raw(libc::ENOSPC)) })
    });
    register_handler("test.raw_edquot", |_ctx, _job| {
        Box::pin(async { Err(raw(libc::EDQUOT)) })
    });
    register_handler("test.enospc", |_ctx, _job| Box::pin(async { Err(full(libc::ENOSPC)) }));
    register_handler("test.edquot", |_ctx, _job| Box::pin(async { Err(full(libc::EDQUOT)) }));
    register_handler("test.53100", |ctx, _job| {
        Box::pin(async move {
            sqlx::raw_sql("do $$ begin raise exception 'x' using errcode = '53100'; end $$")
                .execute(&ctx.pool)
                .await?;
            Ok(None)
        })
    });
    register_handler("test.words", |_ctx, _job| {
        Box::pin(async {
            let words = "StorageFullError: No space left on device, not enough free space for document storage";
            let error = Volume::Temporary.tag(std::io::Error::other(words));
            Err(ownhealth_core::Error::Io(error).into())
        })
    });
    let (db, ctx, _dir) = setup().await?;
    for (kind, attempts, start) in [
        (
            "test.enospc",
            0,
            "StorageFullError: not enough free space for temporary files. ",
        ),
        (
            "test.edquot",
            0,
            "StorageFullError: not enough free space for temporary files. ",
        ),
        (
            "test.raw_enospc",
            0,
            "StorageFullError: not enough free space for server storage. ",
        ),
        (
            "test.raw_edquot",
            0,
            "StorageFullError: not enough free space for server storage. ",
        ),
        (
            "test.53100",
            0,
            "StorageFullError: not enough free space for the database. ",
        ),
        ("test.words", 1, "OSError: "),
    ] {
        let id = add(&db.pool, kind, json!({}), EnqueueOptions::default())
            .await?
            .expect("queued");
        run_one(&ctx, "core", Some(&only(kind))).await?;
        let s = state(&db.pool, id).await?;
        assert_eq!((s.state.as_str(), s.attempts), ("queued", attempts), "{kind} {s:?}");
        assert!(s.last_error.is_some_and(|e| e.starts_with(start)), "{kind}");
    }
    Ok(())
}

/// Jobs that hit the full disk together wake in different minutes, within the promised hour, and the
/// same job always takes the same time.
#[tokio::test]
async fn jobs_that_wait_for_space_do_not_all_wake_together() -> R {
    register_handler("test.full", |_ctx, _job| {
        Box::pin(async {
            let full = ownhealth_core::storage::Full::unmeasured(ownhealth_core::storage::Volume::Documents);
            Err(ownhealth_core::Error::from(full).into())
        })
    });
    let (db, ctx, _dir) = setup().await?;
    let mut minutes = std::collections::BTreeSet::new();
    for _ in 0..5 {
        let id = add(&db.pool, "test.full", json!({}), EnqueueOptions::default())
            .await?
            .expect("queued");
        run_one(&ctx, "core", Some(&only("test.full"))).await?;
        let seconds: f64 =
            sqlx::query_scalar("select extract(epoch from run_after - now())::float8 from job where id = $1")
                .bind(id)
                .fetch_one(&db.pool)
                .await?;
        let planned = jobs::storage_wait_seconds(id);
        assert!(seconds <= planned && seconds > planned - 30.0, "{seconds} of {planned}");
        minutes.insert(planned as i64 / 60);
    }
    assert_eq!(minutes.len(), 5, "{minutes:?}");
    let all: Vec<f64> = (1..=60).map(jobs::storage_wait_seconds).collect();
    assert!(
        all.iter()
            .all(|s| (jobs::WAIT_SECONDS / 2.0..=jobs::WAIT_SECONDS).contains(s))
    );
    Ok(())
}

/// An import that last waited for space starts only when there is some. A first run is not held back, and
/// a job that removes files runs on a full disk.
#[tokio::test]
async fn an_import_that_waited_checks_the_space_before_its_handler() -> R {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ownhealth_core::storage::{Space, Spaces};
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    for kind in ["import.test_space", "test.frees_space"] {
        register_handler(kind, |_ctx, _job| {
            RUNS.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(None) })
        });
    }
    let (db, ctx, _dir) = setup().await?;
    let mut low = ctx.clone();
    low.blobs = ctx.blobs.clone().with_spaces(|| {
        let space = Space {
            volume: 1,
            free: 1 << 20,
        };
        Spaces {
            temporary: space,
            documents: space,
        }
    });
    let kind = only("import.test_space");
    let first = add(&db.pool, "import.test_space", json!({}), EnqueueOptions::default())
        .await?
        .expect("queued");
    run_one(&low, "core", Some(&kind)).await?;
    assert_eq!(state(&db.pool, first).await?.state, "done");
    assert_eq!(RUNS.load(Ordering::SeqCst), 1);

    let id = add(&db.pool, "import.test_space", json!({}), EnqueueOptions::default())
        .await?
        .expect("queued");
    for _ in 0..2 {
        waited_for_space(&db.pool, id).await?;
        assert!(run_one(&low, "core", Some(&kind)).await?.is_some());
        let s = state(&db.pool, id).await?;
        assert_eq!((s.state.as_str(), s.attempts, s.later), ("queued", 0, true), "{s:?}");
        assert_eq!(s.last_error.as_deref(), Some(WAITS_FOR_SPACE));
        assert_eq!(RUNS.load(Ordering::SeqCst), 1, "the handler ran on a full disk");
    }
    ready(&db.pool, id).await?;
    run_one(&ctx, "core", Some(&kind)).await?;
    assert_eq!(state(&db.pool, id).await?.state, "done");
    assert_eq!(RUNS.load(Ordering::SeqCst), 2);

    let frees = add(&db.pool, "test.frees_space", json!({}), EnqueueOptions::default())
        .await?
        .expect("queued");
    waited_for_space(&db.pool, frees).await?;
    run_one(&low, "core", Some(&only("test.frees_space"))).await?;
    assert_eq!(state(&db.pool, frees).await?.state, "done");
    Ok(())
}

/// Only the disk that stopped the import holds it back. One that waited for the database starts, because
/// PostgreSQL's disk cannot be measured, and one whose error named no disk waits for both.
#[tokio::test]
async fn an_import_waits_only_for_the_disk_that_stopped_it() -> R {
    use ownhealth_core::storage::{Full, RUNS_AGAIN, Space, Spaces, Volume};
    register_handler("import.test_volume", |_ctx, _job| Box::pin(async { Ok(None) }));
    let (db, ctx, _dir) = setup().await?;
    let kind = only("import.test_volume");
    const MB: u64 = 1 << 20;
    // free MB for temporary files and for documents, on two disks
    for (free, waited, expected) in [
        ((1, 100), Volume::Temporary, "queued"),
        ((1, 100), Volume::Documents, "done"),
        ((100, 1), Volume::Temporary, "done"),
        ((100, 1), Volume::Documents, "queued"),
        ((1, 1), Volume::Database, "done"),
        ((1, 100), Volume::Server, "queued"),
        ((100, 1), Volume::Server, "queued"),
        ((100, 100), Volume::Server, "done"),
    ] {
        let mut low = ctx.clone();
        low.blobs = ctx.blobs.clone().with_spaces(move || {
            let space = |volume, mb: u64| Space { volume, free: mb * MB };
            Spaces {
                temporary: space(1, free.0),
                documents: space(2, free.1),
            }
        });
        let id = add(&db.pool, "import.test_volume", json!({}), EnqueueOptions::default())
            .await?
            .expect("queued");
        // the text a run on a full disk leaves
        let full = JobError::from(ownhealth_core::Error::from(Full::unmeasured(waited)));
        assert!(full.message.ends_with(RUNS_AGAIN), "{full:?}");
        sqlx::query("update job set last_error = $2 where id = $1")
            .bind(id)
            .bind(full.text())
            .execute(&db.pool)
            .await?;
        run_one(&low, "core", Some(&kind)).await?;
        let s = state(&db.pool, id).await?;
        assert_eq!(s.state, expected, "{free:?} MB free, waited for {waited}: {s:?}");
        // it is not claimed again in this test
        sqlx::query("update job set state = 'done' where id = $1")
            .bind(id)
            .execute(&db.pool)
            .await?;
    }
    Ok(())
}

/// An import waits for space until it is 30 days old. Then it ends as a failed import does: one item for
/// the person, with the storage and what to do, and a run on a full disk no more. A job that brings
/// nothing in keeps waiting.
#[tokio::test]
async fn an_import_does_not_wait_for_space_for_ever() -> R {
    for kind in ["import.test_old", "test.old"] {
        register_handler(kind, |_ctx, _job| {
            Box::pin(async {
                let full = ownhealth_core::storage::Full::unmeasured(ownhealth_core::storage::Volume::Documents);
                Err(ownhealth_core::Error::from(full).into())
            })
        });
    }
    let (db, ctx, _dir) = setup().await?;
    let days = jobs::STORAGE_WAIT_DAYS;
    for (kind, age, expected) in [
        ("import.test_old", days - 1, "queued"),
        ("import.test_old", days + 1, "dead"),
        ("test.old", days + 1, "queued"),
    ] {
        let id = add(&db.pool, kind, json!({}), EnqueueOptions::default())
            .await?
            .expect("queued");
        sqlx::query("update job set created_at = now() - make_interval(days => $2) where id = $1")
            .bind(id)
            .bind(age)
            .execute(&db.pool)
            .await?;
        run_one(&ctx, "core", Some(&only(kind))).await?;
        let s = state(&db.pool, id).await?;
        assert_eq!(s.state, expected, "{kind} after {age} days: {s:?}");
        let items: Vec<String> = sqlx::query_scalar(
            "select payload->>'error' from review_item where kind = 'job_failed' and payload->>'job_id' = $1",
        )
        .bind(id.to_string())
        .fetch_all(&db.pool)
        .await?;
        if expected == "dead" {
            let words = "StorageWaitError: not enough free space for document storage. \
                         The import waited 30 days for space and ended. Import the file again once there is space";
            assert_eq!(s.last_error.as_deref(), Some(words));
            assert_eq!(items, [words]);
        } else {
            assert_eq!(s.last_error.as_deref(), Some(WAITS_FOR_SPACE));
            assert_eq!(items, Vec::<String>::new());
        }
        // it is not claimed again in this test
        sqlx::query("update job set run_after = now() + interval '1 day' where id = $1")
            .bind(id)
            .execute(&db.pool)
            .await?;
    }
    Ok(())
}

/// An import that waits for space stands in nobody's way: the jobs behind it run at once.
#[tokio::test]
async fn an_import_that_waits_for_space_holds_up_no_other_job() -> R {
    register_handler("import.test_first", |_ctx, _job| {
        Box::pin(async {
            let full = ownhealth_core::storage::Full::unmeasured(ownhealth_core::storage::Volume::Documents);
            Err(ownhealth_core::Error::from(full).into())
        })
    });
    register_handler("import.test_second", |_ctx, _job| Box::pin(async { Ok(None) }));
    let (db, ctx, _dir) = setup().await?;
    let mut ids = Vec::new();
    for kind in ["import.test_first", "import.test_second", "test.ok"] {
        ids.extend(add(&db.pool, kind, json!({"n": 1}), EnqueueOptions::default()).await?);
    }
    for _ in 0..3 {
        assert!(run_one(&ctx, "core", None).await?.is_some());
    }
    assert!(run_one(&ctx, "core", None).await?.is_none());
    let mut states = Vec::new();
    for id in ids {
        states.push(state(&db.pool, id).await?.state);
    }
    assert_eq!(states, ["queued", "done", "done"]);
    Ok(())
}

/// The database has no space even to record the wait. The lease runs out and the job runs again, which
/// costs one attempt. (On the last attempt it ends the job: a known limit, docs/design/architecture.md.)
#[tokio::test]
async fn a_wait_the_database_cannot_record_comes_back_through_its_lease() -> R {
    register_handler("test.lost_wait", |ctx, _job| {
        Box::pin(async move {
            sqlx::raw_sql(
                "do $$ begin perform 1 from pg_trigger where tgname = 'no_space'; \
                 if found then raise exception 'x' using errcode = '53100'; end if; end $$",
            )
            .execute(&ctx.pool)
            .await?;
            Ok(None)
        })
    });
    let (db, ctx, _dir) = setup().await?;
    let kind = only("test.lost_wait");
    let id = add(&db.pool, "test.lost_wait", json!({}), EnqueueOptions::default())
        .await?
        .expect("queued");
    no_space_when(&db.pool, "new.state = 'queued'").await?;
    assert!(run_one(&ctx, "core", Some(&kind)).await.is_err());
    sqlx::query("drop trigger no_space on job").execute(&db.pool).await?;
    expire(&db.pool, id).await?;
    assert_eq!(jobs::reap_expired(&db.pool).await?, 1);
    let s = state(&db.pool, id).await?;
    assert_eq!((s.state.as_str(), s.attempts), ("queued", 1), "{s:?}");
    ready(&db.pool, id).await?;
    run_one(&ctx, "core", Some(&kind)).await?;
    let s = state(&db.pool, id).await?;
    assert_eq!((s.state.as_str(), s.attempts), ("done", 2), "{s:?}");
    Ok(())
}
