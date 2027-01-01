//! `queue_health`: one state per kind, told apart with fake jobs. The clock is an argument, so no test
//! sleeps: a job is judged at a time the test picks.

mod common;

use chrono::{DateTime, Duration, Utc};
use common::R;
use ownhealth_core::jobs::{
    self, EnqueueOptions, JobContext, JobError, PARTITION_BOUND, claim, enqueue, register_handler, run_one,
};
use ownhealth_core::queue_health::{KindHealth, QueueHealth, State, check, check_at};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use sqlx::{FromRow, PgPool, Row};

const KINDS: [&str; 5] = ["qh.ok", "qh.flaky", "qh.bad", "qh.long", "source.poll"];

struct Fake {
    db: TestDb,
    ctx: JobContext,
    /// The database's clock at the start of the test.
    start: DateTime<Utc>,
    _dir: tempfile::TempDir,
}

impl Fake {
    async fn new() -> anyhow::Result<Fake> {
        register_handler("qh.ok", |_ctx, _job| Box::pin(async { Ok(None) }));
        register_handler("qh.flaky", |_ctx, _job| {
            Box::pin(async { Err(JobError::retry("temporary")) })
        });
        register_handler("qh.bad", |_ctx, _job| {
            Box::pin(async { Err(JobError::permanent("unreadable file")) })
        });
        let db = TestDb::new().await?;
        let dir = tempfile::tempdir()?;
        let settings = db.settings(dir.path())?;
        let rt = ownhealth_core::Runtime::with_pool(settings, db.pool.clone())?;
        let ctx = JobContext {
            worker_id: "qh-worker".into(),
            ..rt.job_context()
        };
        let start: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&db.pool)
            .await?;
        Ok(Fake {
            db,
            ctx,
            start,
            _dir: dir,
        })
    }

    fn pool(&self) -> &PgPool {
        &self.db.pool
    }

    async fn add(&self, kind: &str, opts: EnqueueOptions<'_>) -> anyhow::Result<i64> {
        let mut c = self.pool().acquire().await?;
        enqueue(&mut c, kind, &json!({}), opts)
            .await?
            .ok_or_else(|| anyhow::anyhow!("{kind} was not queued"))
    }

    async fn run(&self, kind: &str) -> R {
        let ran = run_one(&self.ctx, "core", Some(&[kind.to_string()])).await?;
        anyhow::ensure!(ran.is_some(), "no {kind} was ready");
        Ok(())
    }

    /// The queue judged `after` the start of the test.
    async fn at(&self, after: Duration) -> anyhow::Result<QueueHealth> {
        let mut c = self.pool().acquire().await?;
        Ok(check_at(&mut c, self.start + after, &KINDS.map(String::from)).await?)
    }
}

fn of<'a>(health: &'a QueueHealth, kind: &str) -> &'a KindHealth {
    health
        .kinds
        .iter()
        .find(|k| k.kind == kind)
        .unwrap_or_else(|| panic!("no row for {kind}: {health:?}"))
}

/// Nothing queued is healthy: before the first job, and however long ago the last one succeeded.
#[tokio::test]
async fn a_quiet_empty_queue_is_idle() -> R {
    let f = Fake::new().await?;
    let empty = f.at(Duration::zero()).await?;
    assert!(empty.kinds.is_empty() && empty.ok());
    assert_eq!(empty.state(), State::Idle);

    f.add("qh.ok", EnqueueOptions::default()).await?;
    f.run("qh.ok").await?;
    let soon = f.at(Duration::minutes(5)).await?;
    assert_eq!(of(&soon, "qh.ok").done_last_hour, 1);
    let later = f.at(Duration::days(400)).await?;
    let k = of(&later, "qh.ok");
    assert_eq!((k.state, later.state()), (State::Idle, State::Idle));
    assert_eq!(k.done_last_hour, 0);
    assert!(k.last_success_seconds.is_some_and(|s| s >= 399 * 86400), "{k:?}");
    assert!(later.ok());
    Ok(())
}

/// A job can end after the check read the clock: it ended just now, not in the future.
#[tokio::test]
async fn a_job_that_ends_during_the_check_has_no_negative_age() -> R {
    let f = Fake::new().await?;
    f.add("qh.ok", EnqueueOptions::default()).await?;
    f.run("qh.ok").await?;
    let health = f.at(Duration::seconds(-5)).await?;
    assert_eq!(of(&health, "qh.ok").last_success_seconds, Some(0));
    assert_eq!(health.json()["kinds"][0]["last_success_seconds"], 0);
    Ok(())
}

/// A job asked to run later is not old while it waits for its time, whenever it was made.
#[tokio::test]
async fn a_job_scheduled_for_later_is_not_late() -> R {
    let f = Fake::new().await?;
    let opts = EnqueueOptions {
        run_after: Some(f.start + Duration::days(3)),
        ..EnqueueOptions::default()
    };
    f.add("qh.ok", opts).await?;
    let before = f.at(Duration::days(2)).await?;
    let k = of(&before, "qh.ok");
    assert_eq!((k.state, k.scheduled, k.due), (State::Idle, 1, 0));
    assert_eq!(k.oldest_due_seconds, None);
    // its age counts from the time it was asked for
    let after = f.at(Duration::days(3) + Duration::minutes(1)).await?;
    let k = of(&after, "qh.ok");
    assert_eq!((k.state, k.scheduled, k.due), (State::Working, 0, 1));
    assert_eq!(k.oldest_due_seconds, Some(60));
    Ok(())
}

/// A late job behind a long one is delayed: the long one's worker still renews its lease, so the queue is
/// slow. The same late job with nothing running is stalled.
#[tokio::test]
async fn a_long_job_with_a_live_lease_is_slow_and_the_job_behind_it_delayed() -> R {
    let f = Fake::new().await?;
    let long = f.add("qh.long", EnqueueOptions::default()).await?;
    claim(f.pool(), "core", "w", Some(&["qh.long".to_string()])).await?;
    f.add("qh.ok", EnqueueOptions::default()).await?;
    let hours = Duration::hours(9);
    // what the worker's heartbeat keeps doing
    sqlx::query("update job set locked_until = $2 where id = $1")
        .bind(long)
        .bind(f.start + hours + Duration::minutes(4))
        .execute(f.pool())
        .await?;
    let health = f.at(hours).await?;
    let k = of(&health, "qh.long");
    assert_eq!((k.state, k.running, k.expired), (State::Working, 1, 0));
    let k = of(&health, "qh.ok");
    assert_eq!((k.state, k.due), (State::Delayed, 1));
    assert!(k.oldest_due_seconds.is_some_and(|s| s > 8 * 3600), "{k:?}");
    assert_eq!(health.state(), State::Delayed);
    assert!(health.ok(), "slow is no failure");

    sqlx::query("update job set state = 'done', finished_at = $2, locked_by = null, locked_until = null where id = $1")
        .bind(long)
        .bind(f.start + Duration::hours(1))
        .execute(f.pool())
        .await?;
    let health = f.at(hours).await?;
    assert_eq!(of(&health, "qh.ok").state, State::Stalled);
    assert!(!health.ok());
    Ok(())
}

/// Two large imports can run one after the other while another worker is idle: the second is delayed for as
/// long as the first renews its lease, and stalled when that lease runs out.
#[tokio::test]
async fn a_second_long_job_behind_a_live_one_is_delayed() -> R {
    let f = Fake::new().await?;
    f.add("qh.long", EnqueueOptions::default()).await?;
    f.add("qh.long", EnqueueOptions::default()).await?;
    claim(f.pool(), "core", "w", Some(&["qh.long".to_string()])).await?;
    let hours = Duration::hours(6);
    sqlx::query("update job set locked_until = $1 where state = 'running'")
        .bind(f.start + hours)
        .execute(f.pool())
        .await?;
    let health = f.at(hours - Duration::minutes(1)).await?;
    let k = of(&health, "qh.long");
    assert_eq!((k.state, k.running, k.due), (State::Delayed, 1, 1));
    assert!(k.oldest_due_seconds.is_some_and(|s| s > 5 * 3600), "{k:?}");
    assert!(health.ok());
    let health = f.at(hours + Duration::minutes(1)).await?;
    let k = of(&health, "qh.long");
    assert_eq!((k.state, k.expired, k.due), (State::Stalled, 1, 1));
    Ok(())
}

/// Another queue's work says nothing about this one: scans wait on `ocr` with no OCR worker, while `core`
/// runs.
#[tokio::test]
async fn a_busy_queue_does_not_hide_a_stalled_one() -> R {
    let f = Fake::new().await?;
    let ocr = EnqueueOptions {
        queue: "ocr",
        ..EnqueueOptions::default()
    };
    f.add("qh.ok", ocr).await?;
    f.add("qh.long", EnqueueOptions::default()).await?;
    claim(f.pool(), "core", "w", Some(&["qh.long".to_string()])).await?;
    sqlx::query("update job set locked_until = $1 where state = 'running'")
        .bind(f.start + Duration::hours(2))
        .execute(f.pool())
        .await?;
    let health = f.at(Duration::hours(1)).await?;
    let k = of(&health, "qh.ok");
    assert_eq!((k.queue.as_str(), k.state), ("ocr", State::Stalled));
    assert_eq!(of(&health, "qh.long").state, State::Working);
    assert_eq!(health.state(), State::Stalled);
    Ok(())
}

#[tokio::test]
async fn a_failed_job_that_runs_again_is_retrying() -> R {
    let f = Fake::new().await?;
    f.add("qh.flaky", EnqueueOptions::default()).await?;
    f.run("qh.flaky").await?;
    let health = f.at(Duration::seconds(1)).await?;
    let k = of(&health, "qh.flaky");
    assert_eq!((k.state, k.retrying, k.due), (State::Retrying, 1, 0));
    assert_eq!((k.dead, k.last_success_seconds), (0, None));
    assert!(health.ok());
    Ok(())
}

/// A job that gave up stays `failed` until someone closes its review item. One whose item is gone (its
/// profile was deleted) or was never filed counts for a day.
#[tokio::test]
async fn a_job_that_gave_up_is_failed_until_its_review_item_is_closed() -> R {
    let f = Fake::new().await?;
    let household: uuid::Uuid = sqlx::query_scalar("insert into household (name) values ('Rivera') returning id")
        .fetch_one(f.pool())
        .await?;
    let mut c = f.pool().acquire().await?;
    let payload = json!({"household_id": household});
    enqueue(&mut c, "qh.bad", &payload, EnqueueOptions::default()).await?;
    drop(c);
    f.run("qh.bad").await?;
    let month = Duration::days(30);
    let health = f.at(month).await?;
    let k = of(&health, "qh.bad");
    assert_eq!((k.state, k.dead, k.dead_open), (State::Failed, 1, 1));
    assert!(!health.ok());

    // file removals still owed (`failed`) are the same end for the person
    sqlx::query("update job set state = 'failed'").execute(f.pool()).await?;
    assert_eq!(of(&f.at(month).await?, "qh.bad").state, State::Failed);
    sqlx::query("update job set state = 'dead'").execute(f.pool()).await?;

    let closed = sqlx::query("update review_item set status = 'dismissed' where kind = 'job_failed'")
        .execute(f.pool())
        .await?;
    assert_eq!(closed.rows_affected(), 1);
    let health = f.at(Duration::minutes(1)).await?;
    let k = of(&health, "qh.bad");
    assert_eq!((k.state, k.dead, k.dead_open), (State::Idle, 1, 0));

    // a closed item does not hide file removals that are still owed; once they are queued it counts again
    sqlx::query("update job set state = 'failed'").execute(f.pool()).await?;
    let k = of(&f.at(month).await?, "qh.bad").clone();
    assert_eq!((k.state, k.dead, k.dead_open), (State::Failed, 1, 1));
    assert_eq!(jobs::reap_expired(f.pool()).await?, 1);
    assert_eq!(of(&f.at(Duration::minutes(1)).await?, "qh.bad").state, State::Idle);

    sqlx::query("delete from review_item").execute(f.pool()).await?;
    assert_eq!(of(&f.at(Duration::hours(23)).await?, "qh.bad").state, State::Failed);
    assert_eq!(of(&f.at(Duration::hours(25)).await?, "qh.bad").state, State::Idle);
    Ok(())
}

/// A job of the server itself names no household, so its review item is in nobody's queue and stays open. It
/// counts for a day like one with no item, or the check would say `failed` for ever.
#[tokio::test]
async fn a_failed_job_of_no_household_counts_for_a_day() -> R {
    let f = Fake::new().await?;
    f.add("qh.bad", EnqueueOptions::default()).await?;
    f.run("qh.bad").await?;
    let open: i64 = sqlx::query_scalar(
        "select count(*) from review_item where kind = 'job_failed' and status = 'open' and household_id is null",
    )
    .fetch_one(f.pool())
    .await?;
    assert_eq!(open, 1, "the item is there, and no household has it");
    assert_eq!(of(&f.at(Duration::hours(23)).await?, "qh.bad").state, State::Failed);
    let health = f.at(Duration::hours(25)).await?;
    let k = of(&health, "qh.bad");
    assert_eq!((k.state, k.dead, k.dead_open), (State::Idle, 1, 0));
    assert!(health.ok());
    Ok(())
}

/// A worker that died leaves a lease that runs out: stalled from then on, and retrying once a worker took
/// the job back.
#[tokio::test]
async fn an_expired_lease_is_stalled_until_the_job_is_taken_back() -> R {
    let f = Fake::new().await?;
    let id = f.add("qh.long", EnqueueOptions::default()).await?;
    claim(f.pool(), "core", "w", Some(&["qh.long".to_string()])).await?;
    let live = f.at(Duration::minutes(4)).await?;
    assert_eq!(of(&live, "qh.long").state, State::Working);
    let health = f.at(Duration::minutes(7)).await?;
    let k = of(&health, "qh.long");
    assert_eq!((k.state, k.running, k.expired), (State::Stalled, 0, 1));
    assert!(!health.ok());

    sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
        .bind(id)
        .execute(f.pool())
        .await?;
    assert_eq!(jobs::reap_expired(f.pool()).await?, 1);
    let health = f.at(Duration::seconds(1)).await?;
    let k = of(&health, "qh.long");
    assert_eq!((k.state, k.expired, k.retrying), (State::Retrying, 0, 1));
    Ok(())
}

/// The partition wait is no failure, also for a job that failed before. The error is the one the queue
/// makes from the database's refusal, so a renamed error type fails here.
#[tokio::test]
async fn a_job_that_waits_for_the_partition_switch_is_waiting() -> R {
    let f = Fake::new().await?;
    let probe = format!("create table qh_probe (n int constraint {PARTITION_BOUND} check (n < 0))");
    sqlx::query(sqlx::AssertSqlSafe(probe)).execute(f.pool()).await?;
    let Err(refused) = sqlx::query("insert into qh_probe values (1)").execute(f.pool()).await else {
        anyhow::bail!("the check let the row in");
    };
    let wait = JobError::from(refused);
    assert!(wait.waits);
    waits_with_and_without_a_failure_before(&f, &wait).await
}

/// A full disk is no failure either, also for a job that failed before.
#[tokio::test]
async fn a_job_that_waits_for_disk_space_is_waiting() -> R {
    let f = Fake::new().await?;
    let wait = JobError {
        waits: true,
        ..JobError::typed("StorageFullError", "not enough free space for document storage")
    };
    waits_with_and_without_a_failure_before(&f, &wait).await
}

/// A job that ends its run with `wait` is waiting, with no failed attempt before it and with one.
async fn waits_with_and_without_a_failure_before(f: &Fake, wait: &JobError) -> R {
    let id = f.add("qh.flaky", EnqueueOptions::default()).await?;
    for failed_before in [0, 1] {
        let only = ["qh.flaky".to_string()];
        let Some(job) = claim(f.pool(), "core", "w", Some(&only)).await? else {
            anyhow::bail!("no job was ready");
        };
        assert_eq!(jobs::fail(f.pool(), &job, wait, "w").await?, "queued");
        let attempts: i32 = sqlx::query_scalar("select attempts from job where id = $1")
            .bind(id)
            .fetch_one(f.pool())
            .await?;
        assert_eq!(attempts, failed_before);
        let health = f.at(Duration::minutes(20)).await?;
        let k = of(&health, "qh.flaky");
        assert_eq!((k.state, k.waiting, k.retrying), (State::Waiting, 1, 0));
        assert!(health.ok());
        // then one real failure, and the job is ready again
        sqlx::query("update job set run_after = now()")
            .execute(f.pool())
            .await?;
        f.run("qh.flaky").await?;
        let failed = f.at(Duration::seconds(1)).await?;
        assert_eq!(of(&failed, "qh.flaky").state, State::Retrying);
        sqlx::query("update job set run_after = now()")
            .execute(f.pool())
            .await?;
    }
    Ok(())
}

/// No worker takes a source's poll while its previous one is queued or running (`jobs::claim`), so that
/// poll waits, however long ago it was due.
#[tokio::test]
async fn a_poll_behind_the_previous_poll_is_waiting() -> R {
    let f = Fake::new().await?;
    let previous = EnqueueOptions {
        run_after: Some(f.start + Duration::hours(2)),
        ..EnqueueOptions::dedupe("source.poll:a:previous")
    };
    let previous = f.add("source.poll", previous).await?;
    f.add("source.poll", EnqueueOptions::dedupe("source.poll:a")).await?;
    let polls = ["source.poll".to_string()];
    assert!(claim(f.pool(), "core", "w", Some(&polls)).await?.is_none());
    let health = f.at(Duration::hours(1)).await?;
    let k = of(&health, "source.poll");
    assert_eq!((k.state, k.waiting, k.scheduled, k.due), (State::Waiting, 1, 1, 0));

    sqlx::query("update job set state = 'done', finished_at = now() where id = $1")
        .bind(previous)
        .execute(f.pool())
        .await?;
    let health = f.at(Duration::hours(1)).await?;
    assert_eq!(of(&health, "source.poll").state, State::Stalled);
    Ok(())
}

/// Made-up personal text in every free field of the table, in every job state, reaches neither output. A
/// kind that is not registered is free text too: it counts as `other`.
#[tokio::test]
async fn no_text_of_a_job_reaches_the_output() -> R {
    const MARK: &str = "Lucía Rivera LabNorte analitica-7391.pdf";
    let f = Fake::new().await?;
    let planted = sqlx::query(
        "insert into job (queue, kind, payload, dedupe_key, state, run_after, attempts, locked_by, locked_until, \
           last_error, result, finished_at) \
         select 'core', k, jsonb_build_object('document_id', $1::text, 'filename', $1::text), \
           $1::text || s || k || n, s, now() + make_interval(hours => n - 1), n, $1::text, \
           now() + make_interval(hours => n - 1), $1::text, to_jsonb($1::text), now() \
         from unnest(array['queued', 'running', 'done', 'failed', 'dead']) s \
           cross join generate_series(0, 2) n cross join unnest(array['qh.ok', $1::text]) k",
    )
    .bind(MARK)
    .execute(f.pool())
    .await?;
    assert_eq!(planted.rows_affected(), 30);
    let stored: i64 = sqlx::query_scalar(
        "select count(*) from job where dedupe_key like '%7391%' and last_error like '%7391%' \
         and locked_by like '%7391%' and payload::text like '%7391%' and result::text like '%7391%'",
    )
    .fetch_one(f.pool())
    .await?;
    assert_eq!(stored, 30, "the text is in the table, so the check below can fail");

    let health = f.at(Duration::seconds(1)).await?;
    let kinds: Vec<&str> = health.kinds.iter().map(|k| k.kind.as_str()).collect();
    assert_eq!(kinds, ["other", "qh.ok"]);
    for shown in [health.json().to_string(), health.text()] {
        for part in ["Luc", "Rivera", "LabNorte", "analitica", "7391", ".pdf"] {
            assert!(!shown.contains(part), "{part} in {shown}");
        }
    }
    Ok(())
}

/// The keys are a fixed list: a new one is a decision, not a side effect.
#[tokio::test]
async fn the_json_holds_only_the_agreed_keys_and_the_text_the_same_rows() -> R {
    let f = Fake::new().await?;
    f.add("qh.ok", EnqueueOptions::default()).await?;
    // the registered kinds and the database's own clock
    let mut c = f.pool().acquire().await?;
    let health = check(&mut c).await?;
    let v = health.json();
    let keys = |v: &Value| -> Vec<String> { v.as_object().into_iter().flatten().map(|(k, _)| k.clone()).collect() };
    assert_eq!(keys(&v), ["ok", "state", "checked_at", "kinds"]);
    assert_eq!(
        keys(&v["kinds"][0]),
        [
            "queue",
            "kind",
            "state",
            "due",
            "oldest_due_seconds",
            "scheduled",
            "waiting",
            "retrying",
            "running",
            "expired",
            "dead",
            "dead_open",
            "done_last_hour",
            "last_success_seconds",
        ]
    );
    assert_eq!((&v["ok"], &v["state"]), (&json!(true), &json!("working")));
    let text = health.text();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!((lines.len(), lines[0]), (3, "state: working"), "{text}");
    assert!(lines[2].starts_with("core") && lines[2].contains("qh.ok"), "{text}");
    Ok(())
}

/// The answer of [`check_at`] worked out the plain way: each job gets one class, and the classes are counted. That is
/// slow for a long job table, because PostgreSQL works out the class again for each count.
const PLAIN_SQL: &str = "with items as (select payload->>'job_id' as job_id, bool_or(status = 'open') as is_open \
       from review_item where kind = 'job_failed' and household_id is not null group by 1), \
     judged as (select j.queue, case when j.kind = any($2::text[]) then j.kind else 'other' end as kind, \
         j.run_after, j.finished_at, \
         case when j.state = 'queued' and j.kind = $3 and exists (select 1 from job previous \
             where previous.dedupe_key = j.dedupe_key || $4 and previous.state in ('queued', 'running')) then 'waiting' \
           when j.state = 'queued' and j.run_after <= $1::timestamptz then 'due' \
           when j.state = 'queued' and j.last_error is null then 'scheduled' \
           when j.state = 'queued' and (j.attempts = 0 \
             or j.last_error like any (array['PartitionPendingError:%', 'StorageFullError:%', 'BusyError:%'])) then 'waiting' \
           when j.state = 'queued' then 'retrying' \
           when j.state = 'running' and j.locked_until >= $1::timestamptz then 'running' \
           when j.state = 'running' then 'expired' \
           when j.state = 'done' then 'done' \
           when j.state = 'failed' then 'dead_open' \
           when coalesce(i.is_open, j.finished_at > $1::timestamptz - interval '1 day') then 'dead_open' \
           else 'dead' end as class \
       from job j left join items i on j.state = 'dead' and i.job_id = j.id::text) \
     select queue, kind, \
       count(*) filter (where class = 'due') as due, \
       floor(extract(epoch from $1::timestamptz - min(run_after) filter (where class = 'due')))::bigint \
         as oldest_due_seconds, \
       count(*) filter (where class = 'scheduled') as scheduled, \
       count(*) filter (where class = 'waiting') as waiting, \
       count(*) filter (where class = 'retrying') as retrying, \
       count(*) filter (where class = 'running') as running, \
       count(*) filter (where class = 'expired') as expired, \
       count(*) filter (where class in ('dead', 'dead_open')) as dead, \
       count(*) filter (where class = 'dead_open') as dead_open, \
       count(*) filter (where class = 'done' and finished_at > $1::timestamptz - interval '1 hour') as done_last_hour, \
       floor(extract(epoch from $1::timestamptz - max(finished_at) filter (where class = 'done')))::bigint \
         as last_success_seconds, \
       floor(extract(epoch from $1::timestamptz - max(finished_at)))::bigint as last_end_seconds \
     from judged group by queue, kind order by queue, kind";

/// The answer is that of the plain query, for a mix of every state, error, time, key and review item, at several times.
/// The data holds a case for each field in which a query that reads the wrong jobs gives another value.
#[tokio::test]
async fn the_answer_is_that_of_the_plain_query() -> R {
    let f = Fake::new().await?;
    let household: uuid::Uuid = sqlx::query_scalar("insert into household (name) values ('Rivera') returning id")
        .fetch_one(f.pool())
        .await?;
    // `hashtext` spreads the other columns over the rows, the same way in each run. Some times are a minute later,
    // so that two different answers cannot be equal by chance: every time of `free text 2`, and in each kind the end of
    // the failed jobs (for `qh.bad`, of the dead ones).
    let jobs = sqlx::query(
        "insert into job (queue, kind, payload, dedupe_key, state, run_after, attempts, last_error, locked_until, \
           finished_at) \
         select q, k, '{}'::jsonb, case when hashtext('key' || n) & 3 > 0 then 'key:' || n end, s, \
           $1::timestamptz + shift, hashtext('attempts' || n) & 1, e, \
           case when hashtext('lease' || n) & 3 > 0 then $1::timestamptz + shift end, \
           case when hashtext('end' || n) & 3 > 0 then $1::timestamptz + shift \
             + case when s = case k when 'qh.bad' then 'dead' else 'failed' end then interval '1 minute' \
               else interval '0' end end \
         from (select q, k, s, e, base + case k when 'free text 2' then interval '1 minute' else interval '0' end \
             as shift, row_number() over () as n from unnest(array['core', 'ocr']) q \
           cross join unnest(array['qh.ok', 'qh.bad', 'source.poll', 'free text 1', 'free text 2']) k \
           cross join unnest(array['queued', 'running', 'done', 'failed', 'dead']) s \
           cross join unnest(array[null, 'PartitionPendingError: x', 'StorageFullError: x', 'Timeout: x']) e \
           cross join unnest(array['-30 hours', '-2 hours', '-10 minutes', '2 hours']::interval[]) base) x",
    )
    .bind(f.start)
    .execute(f.pool())
    .await?;
    assert_eq!(jobs.rows_affected(), 800);
    // the previous poll of half of the queued jobs, in a state that holds them back or in one that does not
    let previous = sqlx::query(
        "insert into job (kind, payload, dedupe_key, state, run_after) \
         select 'qh.long', '{}'::jsonb, dedupe_key || ':previous', \
           (array['queued', 'running', 'done', 'dead'])[1 + (hashtext('previous' || id) & 3)], run_after \
         from job where state = 'queued' and dedupe_key is not null and hashtext('half' || id) & 1 = 0",
    )
    .execute(f.pool())
    .await?;
    assert!(previous.rows_affected() > 20);
    // the oldest polls of all wait for a previous one that is queued or running, the next two for none, because theirs
    // ended; one kind has only a job that ended on one queue, and only one that never ended on the other
    let few = sqlx::query(
        "insert into job (queue, kind, payload, dedupe_key, state, run_after, finished_at) \
         select q, k, '{}'::jsonb, key, s, $1::timestamptz + shift, \
           case when s in ('done', 'dead') then $1::timestamptz + shift end \
         from (values ('core', 'source.poll', 'held 1', 'queued', interval '-40 hours'), \
           ('core', 'qh.ok', 'held 1:previous', 'queued', interval '2 hours'), \
           ('core', 'source.poll', 'held 2', 'queued', interval '-40 hours'), \
           ('core', 'qh.ok', 'held 2:previous', 'running', interval '2 hours'), \
           ('core', 'source.poll', 'free 1', 'queued', interval '-35 hours'), \
           ('core', 'qh.ok', 'free 1:previous', 'done', interval '-35 hours'), \
           ('core', 'source.poll', 'free 2', 'queued', interval '-35 hours'), \
           ('core', 'qh.ok', 'free 2:previous', 'dead', interval '-35 hours'), \
           ('core', 'qh.flaky', null, 'done', interval '-30 hours'), \
           ('ocr', 'qh.flaky', null, 'queued', interval '2 hours')) v (q, k, key, s, shift)",
    )
    .bind(f.start)
    .execute(f.pool())
    .await?;
    assert_eq!(few.rows_affected(), 10);
    // no item, an open one, a closed one, one of each, an open one that no household has, and an open one of another
    // kind
    let items = sqlx::query(
        "insert into review_item (household_id, kind, payload, status) \
         select case when v.ours then $1::uuid end, v.kind, jsonb_build_object('job_id', j.id), v.status \
         from job j join (values (0, 'job_failed', 'open', true), (1, 'job_failed', 'dismissed', true), \
           (2, 'job_failed', 'open', true), (2, 'job_failed', 'dismissed', true), (3, 'job_failed', 'open', false), \
           (4, 'candidate_row', 'open', true)) v (part, kind, status, ours) on hashtext('item' || j.id) & 7 = v.part",
    )
    .bind(household)
    .execute(f.pool())
    .await?;
    assert!(items.rows_affected() > 100);

    let kinds = KINDS.map(String::from);
    let mut c = f.pool().acquire().await?;
    // at 2, 3 and 26 hours, jobs stand exactly on the limits: due or lease now, ended an hour ago, ended a day ago
    for hours in [0, -3, 1, 2, 3, 23, 26, 24 * 30] {
        let now = f.start + Duration::hours(hours);
        let health = check_at(&mut c, now, &kinds).await?;
        let rows = sqlx::query(PLAIN_SQL)
            .bind(now)
            .bind(&kinds[..])
            .bind("source.poll")
            .bind(":previous")
            .fetch_all(&mut *c)
            .await?;
        let ends = rows
            .iter()
            .map(|r| -> sqlx::Result<(Option<i64>, Option<i64>)> {
                Ok((r.try_get("last_success_seconds")?, r.try_get("last_end_seconds")?))
            })
            .collect::<sqlx::Result<Vec<_>>>()?;
        // an age below zero shows as zero, so late times must tell the two apart as well
        assert!(
            ends.iter()
                .any(|(well, end)| well != end && well.is_some_and(|s| s > 0 || hours < 23)),
            "no kind has a last end other than its last success after {hours} hours: {ends:?}"
        );
        let mut plain = rows
            .iter()
            .map(KindHealth::from_row)
            .collect::<sqlx::Result<Vec<_>>>()?;
        assert_eq!(health.kinds.len(), plain.len(), "after {hours} hours");
        for (new, old) in health.kinds.iter().zip(&mut plain) {
            // what `check_at` does after its query
            old.state = new.state;
            old.oldest_due_seconds = old.oldest_due_seconds.map(|s| s.max(0));
            old.last_success_seconds = old.last_success_seconds.map(|s| s.max(0));
            assert_eq!(new, old, "after {hours} hours");
        }
        if hours == 0 {
            let sum = |count: fn(&KindHealth) -> i64| plain.iter().map(count).sum::<i64>();
            let seen = [
                sum(|k| k.due),
                sum(|k| k.scheduled),
                sum(|k| k.waiting),
                sum(|k| k.retrying),
                sum(|k| k.running),
                sum(|k| k.expired),
                sum(|k| k.dead - k.dead_open),
                sum(|k| k.dead_open),
                sum(|k| k.done_last_hour),
            ];
            assert!(seen.iter().all(|n| *n > 0), "a class has no job: {seen:?}");
        }
    }
    Ok(())
}

/// What the check costs beside many finished jobs. It prints the numbers and asserts none of them:
/// `cargo test -p ownhealth-core --release --test queue_health -- --ignored --nocapture cost`.
#[tokio::test]
#[ignore = "measures wall time"]
async fn cost_with_many_finished_jobs() -> R {
    let f = Fake::new().await?;
    let mut total = 0;
    for rows in [10_000, 90_000, 900_000] {
        sqlx::query(
            "insert into job (kind, payload, state, attempts, finished_at, result) \
             select (array['qh.ok', 'qh.flaky', 'qh.long'])[1 + n % 3], \
               jsonb_build_object('profile_id', gen_random_uuid(), 'document_id', gen_random_uuid()), 'done', 1, \
               now() - make_interval(secs => n), jsonb_build_object('rows', n) from generate_series(1, $1::int) n",
        )
        .bind(rows)
        .execute(f.pool())
        .await?;
        sqlx::query("analyze job").execute(f.pool()).await?;
        total += rows;
        let mut ms: Vec<u128> = Vec::new();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            f.at(Duration::zero()).await?;
            ms.push(t.elapsed().as_millis());
        }
        ms.sort_unstable();
        let size: String = sqlx::query_scalar("select pg_size_pretty(pg_table_size('job'))")
            .fetch_one(f.pool())
            .await?;
        println!(
            "{total} finished jobs, {size}: median {} ms, slowest {} ms",
            ms[2], ms[4]
        );
    }
    Ok(())
}
