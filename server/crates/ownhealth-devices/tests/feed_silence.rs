//! A push feed that goes silent: 30 days of a phone's Health Auto Export pushes on a fixed clock, with a
//! feed that stops, a late upload, a pause, successful pushes without readings, and recovery. One notice
//! opens per unexpected gap, however often the scheduler runs. Synthetic data for Alex Rivera.

mod common;

use std::ops::Range;

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::{Env, R};
use ownhealth_core::feeds::silent_feeds;
use ownhealth_core::sources::{self, RunOutcome, SourcePatch};
use ownhealth_devices::hae;
use serde_json::{Value, json};
use uuid::Uuid;

/// Hour 0 of every simulation. Long past, so the stamps a real clock leaves never order the passes.
fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).single().unwrap_or_default()
}

fn at(hour: i64) -> DateTime<Utc> {
    start() + Duration::hours(hour)
}

/// A push that holds the hourly steps of `hours`.
fn steps(hours: Range<i64>) -> Value {
    let data: Vec<Value> = hours
        .map(|h| json!({"date": at(h).format("%Y-%m-%d %H:%M:%S +0000").to_string(), "qty": 100 + h % 50, "source": "iPhone de Alex"}))
        .collect();
    json!({"data": {"metrics": [{"name": "step_count", "units": "count", "data": data}]}})
}

/// A push the app sends when it has nothing to say.
fn empty() -> Value {
    json!({"data": {"metrics": []}})
}

/// Alex's phone, added at hour 0.
async fn feed(env: &Env, config: Value) -> anyhow::Result<Uuid> {
    let id = env.source("health_auto_export", Some("alex"), config, None).await?.id;
    sqlx::query("update source set created_at = $2 where id = $1")
        .bind(id)
        .bind(start())
        .execute(&env.db.pool)
        .await?;
    Ok(id)
}

/// One push received at `now`, with its run recorded as the route records it.
async fn deliver(env: &Env, id: Uuid, now: DateTime<Utc>, push: &Value) -> anyhow::Result<RunOutcome> {
    let mut conn = env.db.pool.acquire().await?;
    let source = sources::get_source(&mut conn, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no source"))?;
    let run = sources::begin_run(&mut conn, id, "push", None).await?;
    let done = hae::import_push_at(&mut conn, &env.blobs, &source, &serde_json::to_vec(push)?, now).await?;
    sources::finish_run(&mut conn, run, Ok(&done)).await?;
    sqlx::query("update source_run set started_at = $2, finished_at = $2 where id = $1")
        .bind(run)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    Ok(done)
}

/// Pause or resume the feed at `now`, as the switch on its card does.
async fn switch(env: &Env, id: Uuid, enabled: bool, now: DateTime<Utc>) -> R {
    let mut conn = env.db.pool.acquire().await?;
    let before: Option<DateTime<Utc>> = sqlx::query_scalar("select resumed_at from source where id = $1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    sources::update_source(
        &mut conn,
        id,
        &SourcePatch {
            enabled: Some(enabled),
            ..SourcePatch::default()
        },
    )
    .await?;
    // the switch reads the real clock: a stamp it set is moved to the simulation's
    sqlx::query("update source set resumed_at = $2 where id = $1 and resumed_at is distinct from $3")
        .bind(id)
        .bind(now)
        .bind(before)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[derive(Debug, sqlx::FromRow)]
struct Notice {
    status: String,
    created_at: DateTime<Utc>,
    decided_at: Option<DateTime<Utc>>,
    decision_reason: Option<String>,
    payload: Value,
}

/// Every notice this feed ever got, oldest first.
async fn notices(env: &Env, id: Uuid) -> anyhow::Result<Vec<Notice>> {
    Ok(sqlx::query_as(
        "select status, created_at, decided_at, decision_reason, payload from review_item \
         where kind = 'source_gap' and ref_table = 'source' and ref_id = $1 order by created_at, id",
    )
    .bind(id)
    .fetch_all(&env.db.pool)
    .await?)
}

async fn open(env: &Env, id: Uuid) -> anyhow::Result<usize> {
    Ok(notices(env, id).await?.iter().filter(|n| n.status == "open").count())
}

async fn step_hours(env: &Env, hours: Range<i64>) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from wearable_sample where profile_id = $1 and metric = 'steps' and t >= $2 and t < $3",
    )
    .bind(env.fam.profile("alex"))
    .bind(at(hours.start))
    .bind(at(hours.end))
    .fetch_one(&env.db.pool)
    .await?)
}

/// Hours 0-117 regular; 120-192 the feed stops; 192 a late upload fills the gap; 285-384 paused; 453-552
/// successful pushes bring no new readings; 552 recovery; 645-672 a day of silence, inside the interval.
#[tokio::test]
async fn thirty_days_of_a_push_feed_open_one_notice_per_unexpected_gap() -> R {
    let env = Env::new().await?;
    let id = feed(&env, json!({"expected_hours": 36})).await?;
    let mut wrong = Vec::new();
    for hour in 0..30 * 24 {
        let now = at(hour);
        if hour == 288 {
            switch(&env, id, false, now).await?;
        }
        if hour == 384 {
            switch(&env, id, true, now).await?;
        }
        let silent = [120..192, 288..387, 648..672].iter().any(|quiet| quiet.contains(&hour));
        if hour > 0 && hour % 3 == 0 && !silent {
            let without_readings = (456..552).contains(&hour);
            let push = match hour {
                192 => steps(117..192),
                // an answer with no readings in it, and the last push sent once more
                _ if without_readings && hour % 6 == 0 => empty(),
                _ if without_readings => steps(450..453),
                _ => steps(hour - 3..hour),
            };
            let done = deliver(&env, id, now, &push).await?;
            assert!(done.problems.is_empty() && done.error.is_none(), "{hour}: {done:?}");
            assert_eq!(done.new == 0, without_readings, "{hour}: {done:?}");
        }
        if hour == 191 {
            assert_eq!(
                step_hours(&env, 117..192).await?,
                0,
                "missing readings are not stored as zero"
            );
        }
        // the scheduler runs far more often than anything changes, sometimes twice at once
        sources::scheduler_tick_at(&env.ctx, now).await?;
        if hour == 154 {
            tokio::try_join!(
                sources::scheduler_tick_at(&env.ctx, now),
                sources::scheduler_tick_at(&env.ctx, now),
            )?;
        }
        sources::scheduler_tick_at(&env.ctx, now + Duration::minutes(30)).await?;
        let expected = usize::from((153..192).contains(&hour) || (489..552).contains(&hour));
        let found = open(&env, id).await?;
        if found != expected {
            wrong.push((hour, found));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong hours, first {:?}",
        wrong.len(),
        wrong.first()
    );
    assert_eq!(step_hours(&env, 117..192).await?, 75, "the late upload filled the gap");

    let all = notices(&env, id).await?;
    let got: Vec<_> = all
        .iter()
        .map(|n| {
            (
                n.created_at,
                n.decided_at,
                n.decision_reason.as_deref(),
                n.payload["feed"].as_str(),
            )
        })
        .collect();
    let recovered = Some("sync_recovered");
    let kind = Some("health_auto_export");
    assert_eq!(
        got,
        [
            // the last readings came at hour 117 and at hour 453; the interval is 36 hours
            (at(153) + Duration::minutes(30), Some(at(192)), recovered, kind),
            (at(489) + Duration::minutes(30), Some(at(552)), recovered, kind),
        ]
    );
    for (notice, since) in all.iter().zip(["2026-01-05 21:00 UTC", "2026-01-19 21:00 UTC"]) {
        for lang in ownhealth_core::langs::LANGS {
            let text = notice.payload["message"][lang].as_str().unwrap_or_default();
            assert!(
                text.contains("Health Auto Export") && text.contains(since),
                "{lang}: {text}"
            );
            assert!(!text.contains('{'), "{lang}: {text}");
        }
    }
    Ok(())
}

/// A pause closes an open notice, and the time paused never counts: the interval starts again when the
/// feed is switched back on, and only then can a new notice open.
#[tokio::test]
async fn a_pause_closes_the_notice_and_its_end_opens_none() -> R {
    let env = Env::new().await?;
    let id = feed(&env, json!({"expected_hours": 36})).await?;
    deliver(&env, id, at(3), &steps(0..3)).await?;
    sources::scheduler_tick_at(&env.ctx, at(40)).await?;
    assert_eq!(open(&env, id).await?, 1, "positive control: the feed went silent");

    switch(&env, id, false, at(41)).await?;
    assert_eq!(open(&env, id).await?, 0, "the pause closes the notice at once");
    for hour in [41, 80, 200] {
        sources::scheduler_tick_at(&env.ctx, at(hour)).await?;
        assert_eq!(open(&env, id).await?, 0, "{hour}: paused");
    }
    switch(&env, id, true, at(200)).await?;
    for hour in [200, 220, 236] {
        sources::scheduler_tick_at(&env.ctx, at(hour)).await?;
        assert_eq!(
            open(&env, id).await?,
            0,
            "{hour}: the interval runs from the end of the pause"
        );
    }
    // saving the switch as it already is does not start the interval again
    switch(&env, id, true, at(236)).await?;
    sources::scheduler_tick_at(&env.ctx, at(237)).await?;
    let all = notices(&env, id).await?;
    assert_eq!(all.len(), 2, "{all:?}");
    assert_eq!(all[0].decision_reason.as_deref(), Some("source_unavailable"));
    assert_eq!(all[1].payload["since"], json!(at(200)), "{all:?}");
    Ok(())
}

/// Each feed has the interval a person set on it, and one without an interval opens no notice however long
/// it is silent. A stored value outside the bounds reads as not set. A feed that never sent anything counts
/// from the moment it was added.
#[tokio::test]
async fn the_expected_interval_is_the_feeds_own() -> R {
    let env = Env::new().await?;
    let mut feeds = Vec::new();
    for (config, hours) in [
        (json!({}), None),
        (json!({"expected_hours": 6}), Some(6)),
        (json!({"expected_hours": 36}), Some(36)),
        (json!({"expected_hours": 720}), Some(720)),
        (json!({"expected_hours": null}), None),
        (json!({"expected_hours": 0}), None),
        (json!({"expected_hours": "12"}), None),
    ] {
        feeds.push((feed(&env, config.clone()).await?, config, hours));
    }
    for hour in [6, 7, 36, 37, 720, 721] {
        sources::scheduler_tick_at(&env.ctx, at(hour)).await?;
        for (id, config, hours) in &feeds {
            let expected = usize::from(hours.is_some_and(|h| hour > h));
            assert_eq!(notices(&env, *id).await?.len(), expected, "{config} at hour {hour}");
        }
    }
    Ok(())
}

/// An upgrade finds phones that went silent long ago. None of them opens a notice by itself. When a person
/// sets an interval on one, that feed alone opens its one notice, and removing the interval closes it.
#[tokio::test]
async fn feeds_already_silent_open_nothing_until_a_person_sets_an_interval() -> R {
    let env = Env::new().await?;
    let mut feeds = Vec::new();
    for _ in 0..3 {
        let id = feed(&env, json!({})).await?;
        deliver(&env, id, at(3), &steps(0..3)).await?;
        feeds.push(id);
    }
    for hour in [100, 1000, 5000] {
        sources::scheduler_tick_at(&env.ctx, at(hour)).await?;
        for id in &feeds {
            assert_eq!(notices(&env, *id).await?.len(), 0, "hour {hour}");
        }
    }
    let set = |config: Value| SourcePatch {
        config: Some(config),
        ..SourcePatch::default()
    };
    let mut conn = env.db.pool.acquire().await?;
    sources::update_source(&mut conn, feeds[1], &set(json!({"expected_hours": 36}))).await?;
    for hour in [5001, 5002] {
        sources::scheduler_tick_at(&env.ctx, at(hour)).await?;
        for (n, id) in feeds.iter().enumerate() {
            assert_eq!(open(&env, *id).await?, usize::from(n == 1), "feed {n} at hour {hour}");
        }
    }
    sources::update_source(&mut conn, feeds[1], &set(json!({}))).await?;
    sources::scheduler_tick_at(&env.ctx, at(5003)).await?;
    assert_eq!(open(&env, feeds[1]).await?, 0, "nobody asks to be told any more");
    let all = notices(&env, feeds[1]).await?;
    let reasons: Vec<_> = all.iter().map(|n| n.decision_reason.as_deref()).collect();
    assert_eq!(reasons, [Some("not_watched")], "it did not recover");
    Ok(())
}

/// The silence at a moment counts from the last run that had ended by then: not from one that was still
/// running, and not from the one that started last when an earlier one ended after it.
#[tokio::test]
async fn a_silence_counts_from_the_latest_end_before_its_moment() -> R {
    let env = Env::new().await?;
    let id = feed(&env, json!({"expected_hours": 36})).await?;
    let minute = |m: i64| at(10) + Duration::minutes(m);
    for (started, finished) in [(minute(0), minute(3)), (minute(1), minute(2)), (at(99), at(101))] {
        sqlx::query(
            "insert into source_run (source_id, trigger, started_at, finished_at, status, items_new) \
             values ($1, 'push', $2, $3, 'ok', 5)",
        )
        .bind(id)
        .bind(started)
        .bind(finished)
        .execute(&env.db.pool)
        .await?;
    }
    let mut conn = env.db.pool.acquire().await?;
    let mut since = Vec::new();
    for now in [at(100), at(102), at(138)] {
        let found = silent_feeds(&mut conn, env.fam.profile("alex"), now.date_naive(), now).await?;
        since.push(found.first().map(|s| s.since));
    }
    assert_eq!(since, [Some(minute(3)), None, Some(at(101))]);
    Ok(())
}
