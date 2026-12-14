//! Health Auto Export push (exit criterion "Phone push"): 7 days of 15-minute pushes with overlapping
//! windows import with 0 duplicate samples, and buckets the app re-sends with a larger value end at
//! their final value. Synthetic data for Alex Rivera.

mod common;

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, FixedOffset, TimeZone, Timelike, Utc};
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

/// Run the removals a prune queued: they run once the push commits.
async fn run_removals(env: &Env) -> anyhow::Result<()> {
    ownhealth_auth::household::register();
    ownhealth_core::jobs::drain(&env.ctx, "core", 20, None).await?;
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
    run_removals(&env).await?;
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
    run_removals(&env).await?;
    assert!(
        !env.blobs.exists(owner(alex), &sha),
        "Alex's copy stayed after his last push went"
    );
    assert!(env.blobs.exists(owner(sam), &sha), "Sam's push still names his copy");
    // then Sam's: his copy goes too
    age(theirs.id).await?;
    import(&env, &theirs, &push(start() + Duration::hours(5))).await?;
    run_removals(&env).await?;
    assert!(
        !env.blobs.exists(owner(sam), &sha),
        "Sam's copy stayed after his last push went"
    );
    Ok(())
}

/// An expired push filed before its inbox moved to another person names the old person: the prune
/// removes that person's copy, not a copy of the person the inbox names now. A personal inbox keeps its
/// person now, so the move stands for one made before that rule: the next push reads the inbox as it is.
#[tokio::test]
async fn a_prune_removes_the_copy_of_the_person_the_expired_push_was_filed_to() -> R {
    let env = Env::new().await?;
    let (alex, sam) = (env.fam.profile("alex"), env.fam.profile("sam"));
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let old = serde_json::to_vec(&push(start() + Duration::hours(3)))?;
    let sha = body_sha(&env, &old).await?;
    let mut conn = env.db.pool.acquire().await?;
    hae::import_push(&mut conn, &env.blobs, &source, &old).await?;
    sqlx::query("update source_item set seen_at = now() - make_interval(days => $2) where source_id = $1")
        .bind(source.id)
        .bind(i32::try_from(hae::PUSH_KEEP_DAYS)? + 1)
        .execute(&mut *conn)
        .await?;
    sqlx::query("update source set profile_id = $2 where id = $1")
        .bind(source.id)
        .bind(sam)
        .execute(&mut *conn)
        .await?;
    let source = ownhealth_core::sources::get_source(&mut conn, source.id)
        .await?
        .expect("inbox");
    drop(conn);
    import(&env, &source, &push(start() + Duration::hours(4))).await?;
    let queued: Vec<String> = sqlx::query_scalar(
        "select payload->>'profile_id' from job where kind = $1 and payload->>'blob' = $2 order by id",
    )
    .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
    .bind(&sha)
    .fetch_all(&env.db.pool)
    .await?;
    assert_eq!(
        queued,
        [alex.to_string()],
        "the prune queued the removal for the wrong person"
    );
    run_removals(&env).await?;
    assert!(
        !env.blobs.exists(ownhealth_core::blobs::BlobOwner::Profile(alex), &sha),
        "Alex's copy of the expired push stayed"
    );
    Ok(())
}

/// A body the inbox sent before it moved to another person, sent again after the move, is filed to the
/// new person: the old person's copy goes, since no row of theirs names it any more. A personal inbox
/// keeps its person now, so the move stands for one made before that rule.
#[tokio::test]
async fn a_push_sent_again_after_its_inbox_moved_removes_the_old_persons_copy() -> R {
    let env = Env::new().await?;
    let (alex, sam) = (env.fam.profile("alex"), env.fam.profile("sam"));
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let body = serde_json::to_vec(&push(start() + Duration::hours(3)))?;
    let sha = body_sha(&env, &body).await?;
    let mut conn = env.db.pool.acquire().await?;
    hae::import_push(&mut conn, &env.blobs, &source, &body).await?;
    sqlx::query("update source set profile_id = $2 where id = $1")
        .bind(source.id)
        .bind(sam)
        .execute(&mut *conn)
        .await?;
    let source = ownhealth_core::sources::get_source(&mut conn, source.id)
        .await?
        .expect("inbox");
    hae::import_push(&mut conn, &env.blobs, &source, &body).await?;
    // the same body once more: the item names Sam already, so nothing more is queued
    hae::import_push(&mut conn, &env.blobs, &source, &body).await?;
    drop(conn);
    let queued: Vec<String> = sqlx::query_scalar(
        "select payload->>'profile_id' from job where kind = $1 and payload->>'blob' = $2 order by id",
    )
    .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
    .bind(&sha)
    .fetch_all(&env.db.pool)
    .await?;
    assert_eq!(
        queued,
        [alex.to_string()],
        "the move of the item queued no removal of Alex's copy"
    );
    run_removals(&env).await?;
    let owner = ownhealth_core::blobs::BlobOwner::Profile;
    assert!(
        !env.blobs.exists(owner(alex), &sha),
        "Alex's copy stayed after the item moved to Sam"
    );
    assert!(env.blobs.exists(owner(sam), &sha), "Sam's copy went with Alex's");
    Ok(())
}

/// A push that fails after its prune leaves the pruned bodies in place: the rollback restores their
/// rows, so their files must stay too.
#[tokio::test]
async fn a_push_that_fails_after_its_prune_keeps_the_pruned_files() -> R {
    let env = Env::new().await?;
    let owner = ownhealth_core::blobs::BlobOwner::Profile(env.fam.profile("alex"));
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    import(&env, &source, &push(start() + Duration::hours(3))).await?;
    let old_sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from source_item where source_id = $1")
        .bind(source.id)
        .fetch_one(&env.db.pool)
        .await?;
    sqlx::query("update source_item set seen_at = now() - make_interval(days => $2) where source_id = $1")
        .bind(source.id)
        .bind(i32::try_from(hae::PUSH_KEEP_DAYS)? + 1)
        .execute(&env.db.pool)
        .await?;
    // The first sample write fails, after the prune: its error says what the prune had done by then.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create function fail_after_prune() returns trigger language plpgsql as $f$ begin \
         raise exception 'injected after prune: % expired rows, % removals', \
         (select count(*) from source_item where source_id = '{source}' and blob_sha256 = decode('{old_sha}', 'hex')), \
         (select count(*) from job where kind = '{kind}' and payload->>'blob' = '{old_sha}'); \
         end $f$",
        source = source.id,
        kind = ownhealth_core::blobs::REMOVE_UPLOAD_JOB,
    )))
    .execute(&env.db.pool)
    .await?;
    // one statement per query: a prepared statement takes no second command
    sqlx::query(
        "create trigger fail_after_prune before insert on wearable_sample \
         for each statement execute function fail_after_prune()",
    )
    .execute(&env.db.pool)
    .await?;
    // a bare connection: the push is a transaction of its own
    let mut conn = env.db.pool.acquire().await?;
    let body = serde_json::to_vec(&push(start() + Duration::hours(4)))?;
    let failed = hae::import_push(&mut conn, &env.blobs, &source, &body).await;
    let error = failed.expect_err("a push whose sample write fails imported");
    assert!(
        error
            .to_string()
            .contains("injected after prune: 0 expired rows, 1 removals"),
        "the push did not fail after its prune: {error:?}"
    );
    // The rollback took the removal its prune queued with it: no job is left to remove the file.
    let queued: i64 = sqlx::query_scalar(
        "select count(*) from job where kind = $1 and payload->>'profile_id' = $2 and payload->>'blob' = $3",
    )
    .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
    .bind(env.fam.profile("alex").to_string())
    .bind(&old_sha)
    .fetch_one(&env.db.pool)
    .await?;
    assert_eq!(queued, 0, "a removal of the pruned file outlived the rollback");
    run_removals(&env).await?;
    let rows: i64 =
        sqlx::query_scalar("select count(*) from source_item where source_id = $1 and blob_sha256 = decode($2, 'hex')")
            .bind(source.id)
            .bind(&old_sha)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(rows, 1, "the rollback did not restore the pruned row");
    assert!(
        env.blobs.exists(owner, &old_sha),
        "the pruned file went though its row came back"
    );
    Ok(())
}

/// The hex SHA-256 of a push body, as the push names its file.
async fn body_sha(env: &Env, body: &[u8]) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar("select encode(sha256($1), 'hex')")
        .bind(body)
        .fetch_one(&env.db.pool)
        .await?)
}

/// A transaction that holds `profile`'s file lock of `sha` exclusively, as an upload of the same bytes
/// does, and its backend.
async fn blob_gate(
    env: &Env,
    profile: uuid::Uuid,
    sha: &str,
) -> anyhow::Result<(sqlx::Transaction<'static, sqlx::Postgres>, i32)> {
    let mut gate = env.db.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    ownhealth_core::lock_set::lock_blob(&mut gate, profile, sha, ownhealth_core::lock_set::BlobMode::Exclusive).await?;
    Ok((gate, pid))
}

/// Wait until a backend waits for `profile`'s file lock of `sha` behind `blocker`.
async fn wait_for_blob(env: &Env, blocker: i32, profile: uuid::Uuid, sha: &str) -> anyhow::Result<()> {
    let key = ownhealth_core::lock_set::blob_lock_key(profile, sha);
    for _ in 0..1000 {
        let waiting: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_locks l
             where l.database = (select oid from pg_database where datname = current_database())
             and l.locktype = 'advisory' and not l.granted and l.objsubid = 1
             and ((l.classid::bigint << 32) | l.objid::bigint) = hashtextextended($2, 0)
             and $1 = any(pg_blocking_pids(l.pid)))",
        )
        .bind(blocker)
        .bind(&key)
        .fetch_one(&env.db.pool)
        .await?;
        if waiting {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    anyhow::bail!("no push waited for the file lock {key}")
}

/// Run `change` once a push waits for the file lock the gate holds, then let the push go. The gate goes
/// whatever `change` answers, so a failed step never leaves the push waiting.
async fn while_the_push_waits(
    env: &Env,
    gate: sqlx::Transaction<'static, sqlx::Postgres>,
    gate_pid: i32,
    profile: uuid::Uuid,
    sha: &str,
    change: &'static str,
    binds: &[uuid::Uuid],
) -> anyhow::Result<()> {
    let changed = async {
        wait_for_blob(env, gate_pid, profile, sha).await?;
        let mut tx = env.db.pool.begin().await?;
        sqlx::query("set local lock_timeout = '5s'").execute(&mut *tx).await?;
        let query = binds.iter().fold(sqlx::query(change), |query, id| query.bind(*id));
        query.execute(&mut *tx).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    gate.rollback().await?;
    changed
}

/// An inbox that moves to another person while its push waits for a lock is read again under the push's
/// locks. A personal inbox keeps its person, so the push is out of date: it stores nothing and files no
/// item, neither for the person the request found nor for the one the inbox names now.
#[tokio::test]
async fn a_push_whose_inbox_moves_while_it_waits_stores_nothing() -> R {
    let env = Env::new().await?;
    let (alex, sam) = (env.fam.profile("alex"), env.fam.profile("sam"));
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let body = serde_json::to_vec(&push(start() + Duration::hours(3)))?;
    let sha = body_sha(&env, &body).await?;
    let (gate, gate_pid) = blob_gate(&env, alex, &sha).await?;
    let pushing = async {
        let mut conn = env.db.pool.acquire().await?;
        Ok::<_, anyhow::Error>(hae::import_push(&mut conn, &env.blobs, &source, &body).await)
    };
    let ids = [source.id, sam];
    let moving = while_the_push_waits(
        &env,
        gate,
        gate_pid,
        alex,
        &sha,
        "update source set profile_id = $2 where id = $1",
        &ids,
    );
    let (pushed, moved) = tokio::join!(pushing, moving);
    moved?;
    let error = pushed?.expect_err("a push of an inbox that moved imported");
    assert!(matches!(&error, ownhealth_core::Error::Lifecycle(_)), "{error:?}");
    let filed: i64 = sqlx::query_scalar("select count(*) from source_item where source_id = $1")
        .bind(source.id)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(filed, 0, "the out-of-date push filed an item");
    let owner = ownhealth_core::blobs::BlobOwner::Profile;
    assert!(
        !env.blobs.exists(owner(sam), &sha),
        "the push stored its body for the person the inbox moved to"
    );
    assert!(
        !env.blobs.exists(owner(alex), &sha),
        "the push stored its body for the person the request found"
    );
    Ok(())
}

/// An inbox deleted while its push waits for a lock answers not found, before the push stores anything.
#[tokio::test]
async fn a_push_whose_inbox_goes_while_it_waits_stores_nothing() -> R {
    let env = Env::new().await?;
    let alex = env.fam.profile("alex");
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let body = serde_json::to_vec(&push(start() + Duration::hours(3)))?;
    let sha = body_sha(&env, &body).await?;
    let (gate, gate_pid) = blob_gate(&env, alex, &sha).await?;
    let pushing = async {
        let mut conn = env.db.pool.acquire().await?;
        Ok::<_, anyhow::Error>(hae::import_push(&mut conn, &env.blobs, &source, &body).await)
    };
    let ids = [source.id];
    let deleting = while_the_push_waits(
        &env,
        gate,
        gate_pid,
        alex,
        &sha,
        "delete from source where id = $1",
        &ids,
    );
    let (pushed, deleted) = tokio::join!(pushing, deleting);
    deleted?;
    let error = pushed?.expect_err("a push of a deleted inbox imported");
    assert!(matches!(&error, ownhealth_core::Error::NotFound(_)), "{error:?}");
    assert!(
        !env.blobs.exists(ownhealth_core::blobs::BlobOwner::Profile(alex), &sha),
        "the push stored its body for an inbox that is gone"
    );
    Ok(())
}

/// A removal whose unlink kept failing ends dead, and its job row is then the only record of a file no
/// row names. A later push of the profile puts it back in the queue, once a day at most.
#[tokio::test]
async fn a_later_push_puts_a_dead_removal_back_in_the_queue() -> R {
    let env = Env::new().await?;
    let alex = env.fam.profile("alex");
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let mut conn = env.db.pool.acquire().await?;
    let mut dead = Vec::new();
    for (blob, hours) in [("ab", 48), ("cd", 2)] {
        let payload = json!({"household_id": env.fam.household_id, "profile_id": alex, "blob": blob.repeat(32)});
        let id = ownhealth_core::jobs::enqueue(
            &mut conn,
            ownhealth_core::blobs::REMOVE_UPLOAD_JOB,
            &payload,
            ownhealth_core::jobs::EnqueueOptions::default(),
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("the removal was not queued"))?;
        sqlx::query(
            "update job set state = 'dead', attempts = max_attempts, \
             finished_at = now() - make_interval(hours => $2) where id = $1",
        )
        .bind(id)
        .bind(hours)
        .execute(&mut *conn)
        .await?;
        dead.push(id);
    }
    drop(conn);
    import(&env, &source, &push(start() + Duration::hours(3))).await?;
    let state = |id: i64| {
        sqlx::query_as::<_, (String, i32)>("select state, attempts from job where id = $1")
            .bind(id)
            .fetch_one(&env.db.pool)
    };
    let (requeued, attempts) = state(dead[0]).await?;
    assert_eq!(
        (requeued.as_str(), attempts),
        ("queued", 0),
        "a removal dead for two days stayed dead, or went back without its retries"
    );
    assert_eq!(
        state(dead[1]).await?.0,
        "dead",
        "a removal dead for two hours went back already"
    );
    Ok(())
}

/// A push holds its body's file lock until it commits. A removal of the same bytes that an earlier
/// prune queued waits for the push's row and then keeps the file, instead of removing it while the push
/// is still running.
#[tokio::test]
async fn a_queued_removal_waits_for_a_running_push_of_the_same_body() -> R {
    let env = Env::new().await?;
    let owner = ownhealth_core::blobs::BlobOwner::Profile(env.fam.profile("alex"));
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let body = push(start() + Duration::hours(3));
    import(&env, &source, &body).await?;
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from source_item where source_id = $1")
        .bind(source.id)
        .fetch_one(&env.db.pool)
        .await?;
    sqlx::query("update source_item set seen_at = now() - make_interval(days => $2) where source_id = $1")
        .bind(source.id)
        .bind(i32::try_from(hae::PUSH_KEEP_DAYS)? + 1)
        .execute(&env.db.pool)
        .await?;
    // a later push prunes the old body and queues the removal of its file
    import(&env, &source, &push(start() + Duration::hours(4))).await?;
    // the same body again, on a second inbox, in a push that has not committed yet
    let other = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let mut pushing = env.db.pool.begin().await?;
    let pushing_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *pushing)
        .await?;
    hae::import_push(&mut pushing, &env.blobs, &other, &serde_json::to_vec(&body)?).await?;
    let commit = async {
        // the removal waits on the file lock of these bytes, not on any other lock the push holds
        let waited = wait_for_blob(&env, pushing_pid, env.fam.profile("alex"), &sha).await;
        pushing.commit().await?;
        waited
    };
    let (removed, committed) = tokio::join!(run_removals(&env), commit);
    removed?;
    committed?;
    // the removal ran to its end and found the bytes held, rather than failing on the way
    let job: Option<(String, Option<Value>)> = sqlx::query_as(
        "select state, result from job where kind = $1 and payload->>'profile_id' = $2 and payload->>'blob' = $3",
    )
    .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
    .bind(env.fam.profile("alex").to_string())
    .bind(&sha)
    .fetch_optional(&env.db.pool)
    .await?;
    let (state, result) = job.ok_or_else(|| anyhow::anyhow!("no removal was queued for the old body"))?;
    assert_eq!(state, "done", "{result:?}");
    assert_eq!(result, Some(json!({"removed": false})));
    assert!(
        env.blobs.exists(owner, &sha),
        "the removal took the file of a push that was still running"
    );
    Ok(())
}

/// A push locks its profile before the expired rows it prunes, so a profile deletion that holds the
/// profile and then deletes the profile's inbox rows waits for nothing the push holds: neither fails
/// on a deadlock, and the push goes on once the deletion ends.
#[tokio::test]
async fn a_push_and_a_profile_deletion_never_wait_on_each_other() -> R {
    let env = Env::new().await?;
    let alex = env.fam.profile("alex");
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    import(&env, &source, &push(start() + Duration::hours(3))).await?;
    sqlx::query("update source_item set seen_at = now() - make_interval(days => $2) where source_id = $1")
        .bind(source.id)
        .bind(i32::try_from(hae::PUSH_KEEP_DAYS)? + 1)
        .execute(&env.db.pool)
        .await?;
    // the deletion's first step: the profile row, exclusively
    let mut deleting = env.db.pool.begin().await?;
    let deleting_pid: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(alex)
        .fetch_one(&mut *deleting)
        .await?;
    let body = serde_json::to_vec(&push(start() + Duration::hours(4)))?;
    let pushed = async {
        let mut tx = env.db.pool.begin().await?;
        let out = hae::import_push(&mut tx, &env.blobs, &source, &body).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(out)
    };
    let deleted = async {
        let waited = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "select exists (select 1 from pg_stat_activity where datname = current_database()
                     and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
                )
                .bind(deleting_pid)
                .fetch_one(&env.db.pool)
                .await?;
                if waiting {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        })
        .await;
        // then the rows that hang off the profile, here its inbox's items
        let removed = match waited {
            Ok(Ok(())) => sqlx::query("delete from source_item where source_id = $1")
                .bind(source.id)
                .execute(&mut *deleting)
                .await
                .map(|_| ())
                .map_err(anyhow::Error::from),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => Err(anyhow::anyhow!("the push never waited for the profile")),
        };
        // rolled back, so the push goes on with its profile in place
        deleting.rollback().await?;
        removed
    };
    let (pushed, deleted) = tokio::join!(pushed, deleted);
    deleted.map_err(|error| anyhow::anyhow!("the deletion failed beside the push: {error:#}"))?;
    pushed.map_err(|error| anyhow::anyhow!("the push failed beside the deletion: {error:#}"))?;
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
    assert_eq!((out.seen, out.new, out.duplicate), (1, 1, 0));
    assert_eq!(
        out.problems.iter().map(|p| p.code.as_str()).collect::<Vec<_>>(),
        ["points_ahead"]
    );
    assert_eq!(out.problems[0].message, "3 points dated more than a day ahead");
    Ok(())
}

#[tokio::test]
async fn stale_phone_delivery_cannot_write_after_the_inbox_is_switched_off() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let mut tx = env.db.pool.begin().await?;
    sqlx::query("update source set enabled = false where id = $1")
        .bind(source.id)
        .execute(&mut *tx)
        .await?;
    let body = serde_json::to_vec(&push(start() + Duration::hours(10)))?;
    let refused = hae::import_push(&mut tx, &env.blobs, &source, &body).await.err();
    assert!(
        matches!(&refused, Some(ownhealth_core::Error::Lifecycle(m)) if m == ownhealth_core::sources::STALE_DELIVERY),
        "{refused:?}"
    );
    tx.commit().await?;
    let items: i64 = sqlx::query_scalar("select count(*) from source_item where source_id = $1")
        .bind(source.id)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(items, 0);
    // nor its body: the refusal comes before the file is written
    use sha2::Digest as _;
    let sha = hex::encode(sha2::Sha256::digest(&body));
    assert!(
        !env.blobs
            .exists(ownhealth_core::blobs::BlobOwner::Profile(env.fam.profile("alex")), &sha)
    );
    Ok(())
}
