//! Health Auto Export push (exit criterion "Phone push"): 7 days of 15-minute pushes with overlapping
//! windows import with 0 duplicate samples, and buckets the app re-sends with a larger value end at
//! their final value. Synthetic data for Alex Rivera.

mod common;

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, DurationRound, FixedOffset, TimeZone, Timelike, Utc};
use common::{Env, R};
use ownhealth_core::sources::{RunOutcome, RunProblem};
use ownhealth_devices::hae;
use serde_json::{Value, json};

fn fmt(t: DateTime<Utc>) -> String {
    let tz = FixedOffset::east_opt(3600).unwrap_or_else(|| panic!("offset"));
    t.with_timezone(&tz).format("%Y-%m-%d %H:%M:%S %z").to_string()
}

fn start() -> DateTime<Utc> {
    // 2026-11-02 00:00 +01:00
    Utc.with_ymd_and_hms(2026, 11, 1, 23, 0, 0).single().unwrap_or_default()
}

fn hr_at(i: i64) -> f64 {
    (58 + (i * 7) % 40) as f64
}

fn steps_total(hour: i64) -> f64 {
    (100 + (hour * 37) % 900) as f64
}

const WINDOW_HOURS: i64 = 3;

/// The push the app sends at `now`: the last three hours of heart rate (every 5 min), hourly steps with
/// the open hour partial, last night's sleep (growing while asleep) and the day's resting heart rate.
fn push(now: DateTime<Utc>) -> Value {
    let from = (now - Duration::hours(WINDOW_HOURS)).max(start());
    let mut hr = Vec::new();
    let mut t = start() + Duration::minutes(((from - start()).num_minutes() + 4) / 5 * 5);
    while t < now {
        let i = (t - start()).num_minutes() / 5;
        // the app merges sources on some buckets once the iPhone's data arrives: the same bucket comes
        // with one source at its first push and with two at the next ones
        let source = if i % 13 == 0 && now - t > Duration::minutes(15) {
            "iPhone de Alex|Apple Watch de Alex"
        } else {
            "Apple Watch de Alex"
        };
        hr.push(
            json!({"date": fmt(t), "Min": hr_at(i) - 3.0, "Avg": hr_at(i), "Max": hr_at(i) + 5.0, "source": source}),
        );
        t += Duration::minutes(5);
    }
    let mut steps = Vec::new();
    let mut h = start() + Duration::hours((from - start()).num_hours());
    while h < now {
        let hour = (h - start()).num_hours();
        let done = ((now - h).num_seconds() as f64 / 3600.0).min(1.0);
        let v = (steps_total(hour) * done).floor();
        if v > 0.0 {
            // the iPhone writes the open hour first; the watch's share syncs once the hour is over, and
            // from then on the app sends the bucket with both sources
            let source = if now - h < Duration::hours(1) {
                "iPhone de Alex"
            } else {
                "iPhone de Alex|Apple Watch de Alex"
            };
            steps.push(json!({"date": fmt(h), "qty": v, "source": source}));
        }
        h += Duration::hours(1);
    }
    let local = now + Duration::hours(1);
    let day0 = now - Duration::seconds(i64::from(local.num_seconds_from_midnight()));
    let (bed, wake) = (day0 - Duration::minutes(75), day0 + Duration::minutes(390));
    let mut sleep = Vec::new();
    if now > bed && now - Duration::hours(WINDOW_HOURS) < wake && bed >= start() && wake <= start() + Duration::days(7)
    {
        let end = now.min(wake);
        sleep.push(
            json!({"date": fmt(day0), "totalSleep": (end - bed).num_minutes() as f64 / 60.0,
            "sleepStart": fmt(bed), "sleepEnd": fmt(end), "inBed": 0, "source": "Apple Watch de Alex"}),
        );
    }
    let mut resting = Vec::new();
    if local.hour() >= 8 {
        resting
            .push(json!({"date": fmt(day0), "qty": 52 + (day0 - start()).num_days(), "source": "Apple Watch de Alex"}));
    }
    json!({"data": {"metrics": [
        {"name": "heart_rate", "units": "count/min", "data": hr},
        {"name": "step_count", "units": "count", "data": steps},
        {"name": "sleep_analysis", "units": "hr", "data": sleep},
        {"name": "resting_heart_rate", "units": "count/min", "data": resting},
        {"name": "dietary_water", "units": "mL", "data": [{"date": fmt(now), "qty": 250}]}
    ], "workouts": []}})
}

#[tokio::test]
async fn seven_days_of_overlapping_15_minute_pushes_give_no_duplicates() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let alex = env.fam.profile("alex");
    let pushes = 7 * 24 * 4;
    let mut new_total = 0i64;
    let mut seen_total = 0i64;
    for k in 1..=pushes {
        let now = start() + Duration::minutes(15 * k);
        let body = serde_json::to_vec(&push(now))?;
        let mut tx = env.db.pool.begin().await?;
        let o = hae::import_push(&mut tx, &env.blobs, &source, &body).await?;
        tx.commit().await?;
        new_total += i64::from(o.new);
        seen_total += i64::from(o.seen);
        assert_eq!(o.seen, o.new + o.duplicate);
    }
    let rows = env
        .count("select count(*) from wearable_sample where profile_id = $1", alex)
        .await?;
    let distinct = env
        .count(
            "select count(*) from (select distinct metric, t from wearable_sample where profile_id = $1) d",
            alex,
        )
        .await?;
    // 0 duplicate samples: one row per metric and time, whatever source string a bucket carried
    assert_eq!(rows, distinct, "duplicate samples");
    // and exactly the samples that exist: 7 days of 5-minute HR, 168 hours of steps, the 6 whole nights, 7 days
    let by_metric: Vec<(String, i64)> =
        sqlx::query_as("select metric, count(*) from wearable_sample where profile_id = $1 group by 1 order by 1")
            .bind(alex)
            .fetch_all(&env.db.pool)
            .await?;
    let by_metric: BTreeMap<String, i64> = by_metric.into_iter().collect();
    assert_eq!(
        by_metric,
        BTreeMap::from([
            ("hr".to_string(), 7 * 288),
            ("hr_resting".to_string(), 7),
            ("sleep_asleep".to_string(), 6),
            ("steps".to_string(), 7 * 24),
        ])
    );
    assert_eq!(new_total, rows, "every sample counted new exactly once");
    assert!(
        seen_total > 5 * rows,
        "the windows overlapped: {seen_total} seen for {rows} rows"
    );
    // the open hour was re-sent with more steps at each push; the stored value is the full hour
    let steps: Vec<(DateTime<Utc>, f32)> =
        sqlx::query_as("select t, v from wearable_sample where profile_id = $1 and metric = 'steps' order by t")
            .bind(alex)
            .fetch_all(&env.db.pool)
            .await?;
    for (t, v) in &steps {
        let hour = (*t - start()).num_hours();
        assert_eq!(f64::from(*v), steps_total(hour), "steps at {t}");
    }
    // the night ended at 06:30: 7 h 45 min asleep, not the partial value of the first push
    let sleep: Vec<f32> =
        sqlx::query_scalar("select v from wearable_sample where profile_id = $1 and metric = 'sleep_asleep'")
            .bind(alex)
            .fetch_all(&env.db.pool)
            .await?;
    assert!(sleep.iter().all(|v| (*v - 465.0).abs() < 0.01), "{sleep:?}");
    // one wearable source for the inbox, whatever source strings the buckets carried; the raw pushes
    // are kept as blobs
    let devices: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "select provider, device, external_id from wearable_source where profile_id = $1 and source_id = $2",
    )
    .bind(alex)
    .bind(source.id)
    .fetch_all(&env.db.pool)
    .await?;
    assert_eq!(
        devices,
        vec![("health_auto_export".into(), None, Some(source.id.to_string()))]
    );
    let kept: i64 =
        sqlx::query_scalar("select count(*) from source_item where source_id = $1 and external_id like 'push:%'")
            .bind(source.id)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(kept, pushes);
    // the daily series reads one value per day
    let days = env
        .count(
            "select count(*) from wearable_rollup where profile_id = $1 and metric = 'steps' and bucket = 'day'",
            alex,
        )
        .await?;
    assert_eq!(days, 7);
    Ok(())
}

#[tokio::test]
async fn the_same_push_twice_adds_nothing_and_refused_pushes_write_nothing() -> R {
    let env = Env::new().await?;
    let alex = env.fam.profile("alex");
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let body = serde_json::to_vec(&push(start() + Duration::hours(10)))?;
    let mut c = env.db.pool.acquire().await?;
    let first = hae::import_push(&mut c, &env.blobs, &source, &body).await?;
    let again = hae::import_push(&mut c, &env.blobs, &source, &body).await?;
    assert!(first.new > 0);
    assert_eq!((again.new, again.duplicate, again.seen), (0, first.seen, first.seen));

    let unbound = env.source("health_auto_export", None, json!({}), None).await?;
    let e = hae::import_push(&mut c, &env.blobs, &unbound, &body).await;
    assert!(
        matches!(e, Err(ownhealth_core::Error::Invalid(ref m)) if m.contains("no profile")),
        "{e:?}"
    );
    let other = env
        .source("nightscout", Some("alex"), json!({"base_url": "http://x"}), None)
        .await?;
    assert!(hae::import_push(&mut c, &env.blobs, &other, &body).await.is_err());
    assert!(matches!(
        hae::import_push(&mut c, &env.blobs, &source, b"{\"not\": \"hae\"}").await,
        Err(ownhealth_core::Error::Invalid(_))
    ));
    let rows = env
        .count("select count(*) from wearable_sample where profile_id = $1", alex)
        .await?;
    assert_eq!(rows, i64::from(first.new));
    Ok(())
}

fn import(
    env: &Env,
    source: &ownhealth_core::sources::Source,
    body: &Value,
) -> impl Future<Output = anyhow::Result<RunOutcome>> {
    let body = serde_json::to_vec(body);
    async move {
        let mut c = env.db.pool.acquire().await?;
        Ok(hae::import_push(&mut c, &env.blobs, source, &body?).await?)
    }
}

#[tokio::test]
async fn a_day_bucket_resent_after_the_phone_changed_time_zone_stays_one_sample() -> R {
    let env = Env::new().await?;
    let alex = env.fam.profile("alex");
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let resting = |date: &str, v: i64| {
        json!({"data": {"metrics": [{"name": "resting_heart_rate", "units": "count/min",
            "data": [{"date": date, "qty": v, "source": "Apple Watch de Alex"}]}]}})
    };
    import(&env, &source, &resting("2026-11-02 00:00:00 +0100", 54)).await?;
    // Alex flies east: the app re-sends the same day as local midnight at +02:00
    let o = import(&env, &source, &resting("2026-11-02 00:00:00 +0200", 53)).await?;
    assert_eq!(o.new, 0, "{o:?}");
    let rows: Vec<(DateTime<Utc>, f32, Option<i16>)> = sqlx::query_as(
        "select t, v, tz_offset_min from wearable_sample where profile_id = $1 and metric = 'hr_resting'",
    )
    .bind(alex)
    .fetch_all(&env.db.pool)
    .await?;
    let day = Utc.with_ymd_and_hms(2026, 11, 2, 0, 0, 0).single();
    assert_eq!(
        rows.iter().map(|r| (Some(r.0), r.1, r.2)).collect::<Vec<_>>(),
        vec![(day, 53.0, Some(0))]
    );
    Ok(())
}

#[tokio::test]
async fn resting_heart_rate_west_of_utc_stays_on_its_own_day() -> R {
    let env = Env::new().await?;
    let alex = env.fam.profile("alex");
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let body = json!({"data": {"metrics": [{"name": "resting_heart_rate", "units": "count/min",
        "data": [{"date": "2026-11-02 00:00:00 -0500", "qty": 54, "source": "Apple Watch de Alex"}]}]}});
    import(&env, &source, &body).await?;
    let days: Vec<(DateTime<Utc>, f32)> = sqlx::query_as(
        "select t, v_avg from wearable_rollup where profile_id = $1 and metric = 'hr_resting' and bucket = 'day'",
    )
    .bind(alex)
    .fetch_all(&env.db.pool)
    .await?;
    let day = Utc.with_ymd_and_hms(2026, 11, 2, 0, 0, 0).single().unwrap_or_default();
    assert_eq!(days, vec![(day, 54.0)]);
    Ok(())
}

#[tokio::test]
async fn an_uncharted_metric_without_a_date_is_not_a_problem() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let o = import(
        &env,
        &source,
        &json!({"data": {"metrics": [{"name": "dietary_water", "units": "mL", "data": [{"qty": 250}]}]}}),
    )
    .await?;
    assert_eq!((o.seen, o.problems.len()), (0, 0), "{o:?}");
    Ok(())
}

#[tokio::test]
async fn points_lost_to_an_unknown_unit_make_the_run_partial() -> R {
    let env = Env::new().await?;
    let alex = env.fam.profile("alex");
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let weight = |units: &str, qty: f64| {
        json!({"data": {"metrics": [{"name": "weight_body_mass", "units": units,
            "data": [{"date": "2026-11-02 07:00:00 +0100", "qty": qty}, {"date": "2026-11-03 07:00:00 +0100", "qty": qty}]}]}})
    };
    // stone is not a unit we convert: both points are lost, and the run says so
    let o = import(&env, &source, &weight("stone", 11.0)).await?;
    assert_eq!(
        o.problems,
        vec![RunProblem {
            code: "points_skipped".into(),
            message: "unit:weight_body_mass x2".into()
        }]
    );
    assert_eq!(o.new, 0);
    // lb converts: imported, no problem
    let o = import(&env, &source, &weight("lb", 150.0)).await?;
    assert_eq!((o.new, o.problems.len()), (2, 0), "{o:?}");
    // only metrics and sections we do not chart yet: nothing lost that we would show, the run is ok
    let o = import(
        &env,
        &source,
        &json!({"data": {"metrics": [{"name": "dietary_water", "units": "mL",
            "data": [{"date": "2026-11-02 08:00:00 +0100", "qty": 250}]}], "workouts": [{"name": "Run"}]}}),
    )
    .await?;
    assert_eq!((o.seen, o.problems.len()), (0, 0), "{o:?}");
    let rows = env
        .count("select count(*) from wearable_sample where profile_id = $1", alex)
        .await?;
    assert_eq!(rows, 2);
    Ok(())
}

#[tokio::test]
async fn push_bodies_older_than_the_keep_window_are_removed() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let old_body = push(start() + Duration::hours(3));
    import(&env, &source, &old_body).await?;
    let sha_of = |src: uuid::Uuid| {
        sqlx::query_scalar::<_, String>(
            "select encode(blob_sha256, 'hex') from source_item where source_id = $1 order by seen_at desc limit 1",
        )
        .bind(src)
        .fetch_one(&env.db.pool)
    };
    let old_sha = sha_of(source.id).await?;
    assert!(env.blobs.exists(
        ownhealth_core::blobs::BlobOwner::Profile(env.fam.profile("alex")),
        &old_sha
    ));
    sqlx::query("update source_item set seen_at = now() - make_interval(days => $2) where source_id = $1")
        .bind(source.id)
        .bind(i32::try_from(hae::PUSH_KEEP_DAYS)? + 1)
        .execute(&env.db.pool)
        .await?;
    // a recent push, and the same old body also held by a second inbox: that copy stays
    let other = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let shared = push(start() + Duration::hours(4));
    import(&env, &other, &shared).await?;
    import(&env, &source, &shared).await?;
    let shared_sha = sha_of(other.id).await?;
    sqlx::query("update source_item set seen_at = now() - make_interval(days => $2) where source_id = $1")
        .bind(source.id)
        .bind(i32::try_from(hae::PUSH_KEEP_DAYS)? + 1)
        .execute(&env.db.pool)
        .await?;
    import(&env, &source, &push(start() + Duration::hours(5))).await?;
    let kept: Vec<String> =
        sqlx::query_scalar("select encode(blob_sha256, 'hex') from source_item where source_id = $1 order by seen_at")
            .bind(source.id)
            .fetch_all(&env.db.pool)
            .await?;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(
        !env.blobs.exists(
            ownhealth_core::blobs::BlobOwner::Profile(env.fam.profile("alex")),
            &old_sha
        ),
        "the old push body is gone"
    );
    assert!(
        env.blobs.exists(
            ownhealth_core::blobs::BlobOwner::Profile(env.fam.profile("alex")),
            &shared_sha
        ),
        "another inbox still holds this body"
    );
    assert!(env.blobs.exists(
        ownhealth_core::blobs::BlobOwner::Profile(env.fam.profile("alex")),
        &kept[0]
    ));
    // the samples the pruned pushes brought stay
    let rows = env
        .count(
            "select count(*) from wearable_sample where profile_id = $1",
            env.fam.profile("alex"),
        )
        .await?;
    assert!(rows > 0);
    Ok(())
}

/// Two people's inboxes got the same push body, so each holds a sealed copy under their own key. A
/// copy goes once that person's pushes no longer name it, whoever else still holds the same bytes.
#[tokio::test]
async fn each_persons_copy_of_a_shared_push_goes_with_their_own_last_push() -> R {
    let env = Env::new().await?;
    let (alex, sam) = (env.fam.profile("alex"), env.fam.profile("sam"));
    let mine = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let theirs = env.source("health_auto_export", Some("sam"), json!({}), None).await?;
    let body = push(start() + Duration::hours(3));
    import(&env, &mine, &body).await?;
    import(&env, &theirs, &body).await?;
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from source_item where source_id = $1")
        .bind(mine.id)
        .fetch_one(&env.db.pool)
        .await?;
    let owner = ownhealth_core::blobs::BlobOwner::Profile;
    assert!(env.blobs.exists(owner(alex), &sha) && env.blobs.exists(owner(sam), &sha));
    let age = |src: uuid::Uuid| {
        sqlx::query("update source_item set seen_at = now() - make_interval(days => $2) where source_id = $1")
            .bind(src)
            .bind(i32::try_from(hae::PUSH_KEEP_DAYS).unwrap_or(i32::MAX) + 1)
            .execute(&env.db.pool)
    };
    // Alex's push expires first: his copy goes, Sam's stays
    age(mine.id).await?;
    import(&env, &mine, &push(start() + Duration::hours(4))).await?;
    assert!(
        !env.blobs.exists(owner(alex), &sha),
        "Alex's copy stayed after his last push went"
    );
    assert!(env.blobs.exists(owner(sam), &sha), "Sam's push still names his copy");
    // then Sam's: his copy goes too
    age(theirs.id).await?;
    import(&env, &theirs, &push(start() + Duration::hours(5))).await?;
    assert!(
        !env.blobs.exists(owner(sam), &sha),
        "Sam's copy stayed after his last push went"
    );
    Ok(())
}

#[tokio::test]
async fn a_push_drops_points_more_than_a_day_ahead() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let now = Utc::now();
    let good = fmt(now + Duration::hours(23));
    let future = fmt(now + Duration::hours(25));
    let body = serde_json::to_vec(&json!({"data": {"metrics": [
        {"name": "heart_rate", "data": [{"date": good, "Avg": 65}, {"date": future, "Avg": 66}]},
        {"name": "resting_heart_rate", "data": [{"date": future, "qty": 67}]},
        {"name": "sleep_analysis", "data": [{"sleepStart": good, "sleepEnd": future, "totalSleep": 2}]}
    ]}}))?;
    let mut tx = env.db.pool.begin().await?;
    let out = hae::import_push(&mut tx, &env.blobs, &source, &body).await?;
    tx.commit().await?;
    // the three points ahead were seen and lost
    assert_eq!((out.seen, out.new, out.duplicate), (4, 1, 0));
    assert_eq!(
        out.problems.iter().map(|p| p.code.as_str()).collect::<Vec<_>>(),
        ["points_ahead"]
    );
    assert_eq!(out.problems[0].message, "3 points dated more than a day ahead");
    Ok(())
}

/// The stored values of one metric, oldest first: (start, end, value).
async fn stored(env: &Env, metric: &str) -> anyhow::Result<Vec<(String, Option<String>, f32)>> {
    let rows: Vec<(DateTime<Utc>, Option<DateTime<Utc>>, f32)> =
        sqlx::query_as("select t, t_end, v from wearable_sample where profile_id = $1 and metric = $2 order by t")
            .bind(env.fam.profile("alex"))
            .bind(metric)
            .fetch_all(&env.db.pool)
            .await?;
    let hm = |t: DateTime<Utc>| t.format("%m-%d %H:%M").to_string();
    Ok(rows.into_iter().map(|(t, e, v)| (hm(t), e.map(hm), v)).collect())
}

/// The day rollup's total of one metric for its local day 2026-11-02.
async fn day_total(env: &Env, metric: &str) -> anyhow::Result<Option<f32>> {
    Ok(sqlx::query_scalar(
        "select v_sum from wearable_rollup where profile_id = $1 and metric = $2 and bucket = 'day' \
         and t = '2026-11-02T00:00:00Z'",
    )
    .bind(env.fam.profile("alex"))
    .bind(metric)
    .fetch_optional(&env.db.pool)
    .await?)
}

fn steps(points: &[(&str, f64)]) -> Value {
    let data: Vec<Value> = points
        .iter()
        .map(|(date, qty)| json!({"date": format!("2026-11-02 {date}:00 +0100"), "qty": qty, "source": "iPhone de Alex"}))
        .collect();
    json!({"data": {"metrics": [{"name": "step_count", "units": "count", "data": data}]}})
}

#[tokio::test]
async fn a_retried_older_push_does_not_put_back_its_values() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    // the hour at 10:00 arrives open (100 steps), then closed (350); the phone then retries the first
    // push, whose answer it lost
    let first = steps(&[("10:00", 100.0)]);
    import(&env, &source, &first).await?;
    import(&env, &source, &steps(&[("10:00", 350.0)])).await?;
    let again = import(&env, &source, &first).await?;
    assert_eq!((again.seen, again.new, again.duplicate), (1, 0, 1), "{again:?}");
    assert_eq!(stored(&env, "steps").await?, vec![("11-02 09:00".into(), None, 350.0)]);
    assert_eq!(day_total(&env, "steps").await?, Some(350.0));
    // a new push that lowers the hour is a correction, and it is taken
    import(&env, &source, &steps(&[("10:00", 320.0)])).await?;
    assert_eq!(stored(&env, "steps").await?, vec![("11-02 09:00".into(), None, 320.0)]);
    assert_eq!(day_total(&env, "steps").await?, Some(320.0));
    Ok(())
}

#[tokio::test]
async fn an_hour_sent_in_halves_and_then_whole_counts_once() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    // half-hour buckets, then the phone goes back to hourly ones: the 10:30 half is part of the hour
    import(
        &env,
        &source,
        &steps(&[("09:30", 30.0), ("10:00", 40.0), ("10:30", 60.0)]),
    )
    .await?;
    import(&env, &source, &steps(&[("10:00", 100.0), ("11:00", 70.0)])).await?;
    assert_eq!(
        stored(&env, "steps").await?,
        vec![
            ("11-02 08:30".into(), None, 30.0),
            ("11-02 09:00".into(), None, 100.0),
            ("11-02 10:00".into(), None, 70.0),
        ]
    );
    assert_eq!(day_total(&env, "steps").await?, Some(200.0));
    // and back to halves: the hour becomes its two halves
    import(&env, &source, &steps(&[("10:00", 45.0), ("10:30", 55.0)])).await?;
    assert_eq!(day_total(&env, "steps").await?, Some(200.0));
    // a push that lost a point of the metric holds only part of its range: nothing of it is retired
    let lossy = json!({"data": {"metrics": [{"name": "step_count", "units": "count", "data": [
        {"date": "2026-11-02 10:00:00 +0100", "qty": 100},
        {"date": "2026-11-02 10:15:00 +0100"},
        {"date": "2026-11-02 11:00:00 +0100", "qty": 70}]}]}});
    import(&env, &source, &lossy).await?;
    assert_eq!(
        stored(&env, "steps").await?.len(),
        4,
        "the 10:30 half stays while a point of the push was lost"
    );
    Ok(())
}

#[tokio::test]
async fn the_last_hour_of_a_push_covers_its_halves_too() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    import(
        &env,
        &source,
        &steps(&[("10:00", 40.0), ("10:30", 60.0), ("11:00", 30.0), ("11:30", 50.0)]),
    )
    .await?;
    // back to hourly buckets: the last one, 11:00, holds its 11:30 half as well
    import(&env, &source, &steps(&[("10:00", 100.0), ("11:00", 80.0)])).await?;
    assert_eq!(
        stored(&env, "steps").await?,
        vec![("11-02 09:00".into(), None, 100.0), ("11-02 10:00".into(), None, 80.0)]
    );
    assert_eq!(day_total(&env, "steps").await?, Some(180.0));
    Ok(())
}

/// A push of one steps bucket and some active energy, all without their end.
fn steps_and_energy(step: (&str, f64), energy: &[(&str, Option<&str>, f64)]) -> Value {
    let at = |t: &str| format!("2026-11-02 {t}:00 +0100");
    let energy: Vec<Value> = energy
        .iter()
        .map(|(t, end, qty)| match end {
            Some(end) => json!({"date": at(t), "end": at(end), "qty": qty}),
            None => json!({"date": at(t), "qty": qty}),
        })
        .collect();
    json!({"data": {"metrics": [
        {"name": "step_count", "units": "count", "data": [{"date": at(step.0), "qty": step.1}]},
        {"name": "active_energy", "units": "kcal", "data": energy}]}})
}

#[tokio::test]
async fn a_lone_bucket_takes_the_step_and_the_range_of_its_push() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    import(&env, &source, &steps(&[("10:00", 40.0), ("10:30", 60.0)])).await?;
    // the other metric of the push comes in hourly buckets: the lone 10:00 steps bucket is an hour
    import(
        &env,
        &source,
        &steps_and_energy(("10:00", 100.0), &[("09:00", None, 5.0), ("10:00", None, 7.0)]),
    )
    .await?;
    assert_eq!(stored(&env, "steps").await?, vec![("11-02 09:00".into(), None, 100.0)]);
    assert_eq!(day_total(&env, "steps").await?, Some(100.0));
    // halves again, then a push whose energy reading runs to 11:00: the push covers 10:30
    import(&env, &source, &steps(&[("10:00", 40.0), ("10:30", 60.0)])).await?;
    import(
        &env,
        &source,
        &steps_and_energy(("10:00", 100.0), &[("10:00", Some("11:00"), 7.0)]),
    )
    .await?;
    assert_eq!(stored(&env, "steps").await?, vec![("11-02 09:00".into(), None, 100.0)]);
    assert_eq!(day_total(&env, "steps").await?, Some(100.0));
    Ok(())
}

#[tokio::test]
async fn an_hour_with_its_end_sent_in_halves_and_then_whole_counts_once() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let energy = |points: &[(&str, &str, f64)]| {
        let data: Vec<Value> = points
            .iter()
            .map(|(from, to, qty)| {
                json!({"date": format!("2026-11-02 {from}:00 +0100"), "end": format!("2026-11-02 {to}:00 +0100"), "qty": qty})
            })
            .collect();
        json!({"data": {"metrics": [{"name": "active_energy", "units": "kcal", "data": data}]}})
    };
    import(
        &env,
        &source,
        &energy(&[("10:00", "10:30", 40.0), ("10:30", "11:00", 60.0)]),
    )
    .await?;
    import(&env, &source, &energy(&[("10:00", "11:00", 100.0)])).await?;
    assert_eq!(day_total(&env, "active_energy").await?, Some(100.0));
    // the next hour, alone, leaves this one as it is
    import(&env, &source, &energy(&[("11:00", "12:00", 20.0)])).await?;
    assert_eq!(day_total(&env, "active_energy").await?, Some(120.0));
    Ok(())
}

fn night(start: &str, end: &str, hours: f64) -> Value {
    json!({"date": "2026-11-02 00:00:00 +0100", "totalSleep": hours, "sleepStart": start, "sleepEnd": end,
        "inBed": 0, "source": "Apple Watch de Alex"})
}

fn sleep_push(rows: Vec<Value>) -> Value {
    json!({"data": {"metrics": [{"name": "sleep_analysis", "units": "hr", "data": rows}]}})
}

#[tokio::test]
async fn a_night_the_watch_revised_counts_once_and_a_nap_stays() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let first = night("2026-11-01 23:00:00 +0100", "2026-11-02 07:00:00 +0100", 8.0);
    import(&env, &source, &sleep_push(vec![first])).await?;
    // a nap the next afternoon, in a push of its own
    let nap = night("2026-11-02 15:00:00 +0100", "2026-11-02 15:30:00 +0100", 0.5);
    import(&env, &source, &sleep_push(vec![nap.clone()])).await?;
    // the watch moves the start of the night to 23:15
    let revised = night("2026-11-01 23:15:00 +0100", "2026-11-02 07:00:00 +0100", 7.75);
    import(&env, &source, &sleep_push(vec![revised.clone()])).await?;
    assert_eq!(
        stored(&env, "sleep_asleep").await?,
        vec![
            ("11-01 22:15".into(), Some("11-02 06:00".into()), 465.0),
            ("11-02 14:00".into(), Some("11-02 14:30".into()), 30.0),
        ]
    );
    assert_eq!(day_total(&env, "sleep_asleep").await?, Some(495.0));
    // both edges move, and the push carries the nap too: still one night and the nap
    let both = night("2026-11-01 23:05:00 +0100", "2026-11-02 06:50:00 +0100", 7.75);
    import(&env, &source, &sleep_push(vec![both, nap])).await?;
    assert_eq!(stored(&env, "sleep_asleep").await?.len(), 2);
    assert_eq!(day_total(&env, "sleep_asleep").await?, Some(495.0));
    Ok(())
}

#[tokio::test]
async fn a_sleep_stage_split_in_two_and_joined_again_counts_once() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let stage = |from: &str, to: &str, value: &str| json!({"startDate": format!("2026-11-02 {from}:00 +0100"), "endDate": format!("2026-11-02 {to}:00 +0100"), "value": value});
    import(&env, &source, &sleep_push(vec![stage("01:00", "03:00", "Core")])).await?;
    import(
        &env,
        &source,
        &sleep_push(vec![stage("01:00", "02:00", "Core"), stage("02:00", "03:00", "Deep")]),
    )
    .await?;
    assert_eq!(day_total(&env, "sleep_asleep").await?, Some(120.0));
    // A fresh summary joins the stages. Repeating the original Core body would be a stale retry.
    import(&env, &source, &sleep_push(vec![stage("01:00", "03:00", "Asleep")])).await?;
    assert_eq!(
        stored(&env, "sleep_asleep").await?,
        vec![("11-02 00:00".into(), Some("11-02 02:00".into()), 120.0)]
    );
    assert_eq!(day_total(&env, "sleep_asleep").await?, Some(120.0));
    Ok(())
}

#[tokio::test]
async fn a_push_whose_points_all_fail_is_a_failed_sync_and_says_why() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let night = |extra: Value| {
        let mut row = json!({"date": "2026-11-02 00:00:00 +0100", "sleepStart": "2026-11-01 23:00:00 +0100",
            "sleepEnd": "2026-11-02 06:00:00 +0100", "source": "Apple Watch de Alex"});
        row.as_object_mut()
            .unwrap_or_else(|| panic!("row"))
            .extend(extra.as_object().cloned().unwrap_or_default());
        row
    };
    let sleep_in = |units: &str, row: Value| json!({"data": {"metrics": [{"name": "sleep_analysis", "units": units, "data": [row]}]}});
    let run = |body: Value| {
        let env = &env;
        let source = &source;
        async move {
            let run =
                ownhealth_core::sources::begin_run(&mut *env.db.pool.acquire().await?, source.id, "push", None).await?;
            let o = import(env, source, &body).await?;
            ownhealth_core::sources::finish_run(&mut *env.db.pool.acquire().await?, run, Ok(&o)).await?;
            let status: String = sqlx::query_scalar("select status from source_run where id = $1")
                .bind(run)
                .fetch_one(&env.db.pool)
                .await?;
            anyhow::Ok((o, status))
        }
    };
    // a night without its length, and a night of 420 "hours" (minutes sent as hours): nothing arrives,
    // and the run is an error, not a sync
    for row in [night(json!({})), night(json!({"totalSleep": 420}))] {
        let (o, status) = run(sleep_in("hr", row)).await?;
        assert_eq!((o.seen, o.new, status.as_str()), (1, 0, "error"), "{o:?}");
        assert_eq!(o.problems[0].message, "bad_point:sleep_analysis x1");
    }
    // the same night in minutes reads: 420 minutes
    let (o, status) = run(sleep_in("min", night(json!({"totalSleep": 420})))).await?;
    assert_eq!((o.new, status.as_str()), (1, "ok"), "{o:?}");
    assert_eq!(stored(&env, "sleep_asleep").await?[0].2, 420.0);
    // a unit of sleep we do not know
    let (o, status) = run(sleep_in("fortnights", night(json!({"totalSleep": 1})))).await?;
    assert_eq!((o.seen, status.as_str()), (1, "error"), "{o:?}");
    assert_eq!(o.problems[0].message, "unit:sleep_analysis x1");
    // Awake and a night of no sleep read, and bring nothing: an empty sync, not a failure
    let awake =
        json!({"startDate": "2026-11-02 03:00:00 +0100", "endDate": "2026-11-02 03:10:00 +0100", "value": "Awake"});
    let (o, status) = run(sleep_in("hr", awake)).await?;
    assert_eq!((o.seen, o.problems.len(), status.as_str()), (0, 0, "ok"), "{o:?}");
    let (o, status) = run(sleep_in("hr", night(json!({"totalSleep": 0})))).await?;
    assert_eq!((o.seen, o.problems.len(), status.as_str()), (0, 0, "ok"), "{o:?}");
    // a metric whose points are not a list loses that metric; the others arrive
    let mixed = json!({"data": {"metrics": [
        {"name": "step_count", "units": "count", "data": {"date": "2026-11-02 10:00:00 +0100", "qty": 5}},
        {"name": "heart_rate", "units": "count/min", "data": [{"date": "2026-11-02 10:00:00 +0100", "Avg": 70}]}]}});
    let (o, status) = run(mixed).await?;
    assert_eq!((o.seen, o.new, status.as_str()), (2, 1, "partial"), "{o:?}");
    // metrics that are not a list: the push does not read at all
    let e = import(&env, &source, &json!({"data": {"metrics": {"name": "step_count"}}})).await;
    assert!(
        e.as_ref()
            .is_err_and(|e| e.to_string().contains("\"data.metrics\" must be a list")),
        "{e:?}"
    );
    // a valid empty push is an empty sync
    let (o, status) = run(json!({"data": {"metrics": []}})).await?;
    assert_eq!((o.seen, status.as_str()), (0, "ok"));
    Ok(())
}

#[tokio::test]
async fn a_positive_in_bed_without_start_marks_in_bed_lossy_and_keeps_asleep() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let row = |from: &str, to: &str, asleep: f64, bed_start: Option<&str>, bed_end: Option<&str>, bed: f64| {
        let mut obj = json!({
            "date": "2026-11-02 00:00:00 +0100",
            "totalSleep": asleep,
            "sleepStart": format!("2026-11-02 {from}:00 +0100"),
            "sleepEnd": format!("2026-11-02 {to}:00 +0100"),
            "inBed": bed,
            "source": "Apple Watch de Alex",
        });
        if let Some(s) = bed_start {
            obj["inBedStart"] = json!(format!("2026-11-02 {s}:00 +0100"));
        }
        if let Some(e) = bed_end {
            obj["inBedEnd"] = json!(format!("2026-11-02 {e}:00 +0100"));
        }
        obj
    };
    import(
        &env,
        &source,
        &sleep_push(vec![
            row("00:00", "01:00", 1.0, Some("00:00"), Some("01:00"), 1.0),
            row("02:00", "03:00", 1.0, Some("02:00"), Some("03:00"), 1.0),
            row("04:00", "05:00", 1.0, Some("04:00"), Some("05:00"), 1.0),
        ]),
    )
    .await?;
    let o = import(
        &env,
        &source,
        &sleep_push(vec![
            row("00:00", "01:00", 1.0, Some("00:00"), Some("01:00"), 1.0),
            // valid totalSleep, positive inBed, missing inBedStart
            row("02:00", "03:00", 0.75, None, Some("03:00"), 1.0),
            row("04:00", "05:00", 1.0, Some("04:00"), Some("05:00"), 1.0),
        ]),
    )
    .await?;
    assert_eq!(
        o.problems,
        vec![RunProblem {
            code: "points_skipped".into(),
            message: "bad_point:sleep_analysis x1".into(),
        }]
    );
    // The valid asleep update arrived, and the existing 02:00-03:00 in-bed row was not retired.
    assert_eq!(
        stored(&env, "sleep_asleep").await?,
        vec![
            ("11-01 23:00".into(), Some("11-02 00:00".into()), 60.0),
            ("11-02 01:00".into(), Some("11-02 02:00".into()), 45.0),
            ("11-02 03:00".into(), Some("11-02 04:00".into()), 60.0),
        ]
    );
    assert_eq!(stored(&env, "sleep_in_bed").await?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn a_replayed_push_accepts_previously_future_points_without_overwriting_accepted_ones() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    // the clock near the real one: the push bodies' rows are pruned by their real age
    let t0 = Utc::now().duration_trunc(Duration::minutes(1))?;
    let past = fmt(t0 - Duration::hours(1));
    let future = fmt(t0 + Duration::hours(25));
    let body = serde_json::to_vec(&json!({"data": {"metrics": [
        {"name": "step_count", "units": "count", "data": [
            {"date": past, "qty": 100},
            {"date": future, "qty": 250}
        ]}
    ]}}))?;
    let mut c = env.db.pool.acquire().await?;
    let first = hae::import_push_at(&mut c, &env.blobs, &source, &body, t0).await?;
    assert_eq!((first.seen, first.new, first.duplicate), (2, 1, 0), "{first:?}");
    assert_eq!(first.problems.len(), 1);

    // A newer push updates the accepted point before the replay arrives.
    let update = serde_json::to_vec(&json!({"data": {"metrics": [
        {"name": "step_count", "units": "count", "data": [{"date": past, "qty": 350}]}
    ]}}))?;
    hae::import_push_at(&mut c, &env.blobs, &source, &update, t0 + Duration::hours(1)).await?;

    // Two hours later, the same body passes the time guard: the previously refused point is stored,
    // while the already-accepted point keeps its newer 350 value.
    let replay = hae::import_push_at(&mut c, &env.blobs, &source, &body, t0 + Duration::hours(2)).await?;
    assert_eq!((replay.seen, replay.new, replay.duplicate), (2, 1, 1), "{replay:?}");
    assert!(replay.problems.is_empty(), "{replay:?}");
    let hm = |t: DateTime<Utc>| t.format("%m-%d %H:%M").to_string();
    assert_eq!(
        stored(&env, "steps").await?,
        vec![
            (hm(t0 - Duration::hours(1)), None, 350.0),
            (hm(t0 + Duration::hours(25)), None, 250.0)
        ]
    );

    // A third delivery of the same body counts both as duplicates.
    let again = hae::import_push_at(&mut c, &env.blobs, &source, &body, t0 + Duration::hours(3)).await?;
    assert_eq!((again.seen, again.new, again.duplicate), (2, 0, 2), "{again:?}");
    Ok(())
}
