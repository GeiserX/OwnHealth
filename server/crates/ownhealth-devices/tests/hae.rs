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

/// The removal jobs the pruned pushes queued (`blobs::queue_removal`), run to the end.
async fn removals(env: &Env) -> anyhow::Result<usize> {
    let kinds = [ownhealth_core::blobs::REMOVE_UPLOAD_JOB.to_string()];
    Ok(ownhealth_core::jobs::drain(&env.ctx, "core", 10, Some(&kinds)).await?)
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
    removals(&env).await?;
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
    removals(&env).await?;
    assert!(
        !env.blobs.exists(owner(alex), &sha),
        "Alex's copy stayed after his last push went"
    );
    assert!(env.blobs.exists(owner(sam), &sha), "Sam's push still names his copy");
    // then Sam's: his copy goes too
    age(theirs.id).await?;
    import(&env, &theirs, &push(start() + Duration::hours(5))).await?;
    removals(&env).await?;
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
    removals(&env).await?;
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
    removals(&env).await?;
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
    removals(&env).await?;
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
    let (removed, committed) = tokio::join!(removals(&env), commit);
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
    // the three points ahead were seen and lost
    assert_eq!((out.seen, out.new, out.duplicate), (4, 1, 0));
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
async fn a_refused_value_never_revises_the_reading_it_replaces() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    import(&env, &source, &steps(&[("10:00", 40.0), ("10:30", 60.0)])).await?;
    // hourly buckets again, but the 10:30 half arrives as a count no body could make: it is refused,
    // and the push no longer holds every steps bucket of its range, so the stored half stays
    let o = import(
        &env,
        &source,
        &steps(&[("10:00", 100.0), ("10:30", -5.0), ("11:00", 70.0)]),
    )
    .await?;
    assert_eq!((o.seen, o.new, o.duplicate), (3, 1, 1), "{o:?}");
    assert_eq!(
        o.problems.iter().map(|p| p.message.as_str()).collect::<Vec<_>>(),
        ["invalid:step_count x1"],
        "{o:?}"
    );
    assert_eq!(
        stored(&env, "steps").await?,
        vec![
            ("11-02 09:00".into(), None, 100.0),
            ("11-02 09:30".into(), None, 60.0),
            ("11-02 10:00".into(), None, 70.0),
        ]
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
async fn an_unreadable_in_bed_time_marks_in_bed_lossy_and_keeps_asleep() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let row = |from: &str, to: &str, asleep: f64, bed: Value| {
        json!({"date": "2026-11-02 00:00:00 +0100", "totalSleep": asleep,
            "sleepStart": format!("2026-11-02 {from}:00 +0100"), "sleepEnd": format!("2026-11-02 {to}:00 +0100"),
            "inBed": bed, "inBedStart": format!("2026-11-02 {from}:00 +0100"),
            "inBedEnd": format!("2026-11-02 {to}:00 +0100"), "source": "Apple Watch de Alex"})
    };
    let night = |asleep: f64, middle: Value| {
        sleep_push(vec![
            row("00:00", "01:00", 1.0, json!(1.0)),
            row("02:00", "03:00", asleep, middle),
            row("04:00", "05:00", 1.0, json!(1.0)),
        ])
    };
    // the middle night is an hour asleep, then revised to 45 minutes beside an unreadable time in bed
    import(&env, &source, &night(1.0, json!(1.0))).await?;
    assert_eq!(stored(&env, "sleep_asleep").await?[1].2, 60.0);
    let o = import(&env, &source, &night(0.75, json!("unknown"))).await?;
    assert_eq!(
        o.problems,
        vec![RunProblem {
            code: "points_skipped".into(),
            message: "bad_point:sleep_analysis x1".into(),
        }]
    );
    // the asleep update arrived; the stored 02:00-03:00 in-bed reading was not retired
    assert_eq!(stored(&env, "sleep_asleep").await?[1].2, 45.0);
    assert_eq!(stored(&env, "sleep_in_bed").await?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn a_retried_push_does_not_put_back_an_interval_a_later_push_revised() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let t0 = Utc::now().duration_trunc(Duration::minutes(1))?;
    let stage = |from: DateTime<Utc>, to: DateTime<Utc>| {
        serde_json::to_vec(&sleep_push(vec![
            json!({"startDate": fmt(from), "endDate": fmt(to), "value": "Core"}),
        ]))
    };
    let at = |h: i64, m: i64| t0 + Duration::hours(h) + Duration::minutes(m);
    // push A sends a stage that starts past the day ahead: refused, but its delivery is recorded
    let a = stage(at(24, 30), at(25, 0))?;
    let mut c = env.db.pool.acquire().await?;
    hae::import_push_at(&mut c, &env.blobs, &source, &a, t0).await?;
    // push B, an hour later, sends the revised stage, which starts 15 minutes later
    let b = stage(at(24, 45), at(25, 0))?;
    hae::import_push_at(&mut c, &env.blobs, &source, &b, at(1, 0)).await?;
    // A again: its stage now reads, but B revised that range, so it does not come back
    let again = hae::import_push_at(&mut c, &env.blobs, &source, &a, at(2, 0)).await?;
    assert_eq!((again.seen, again.new), (1, 0), "{again:?}");
    let hm = |t: DateTime<Utc>| t.format("%m-%d %H:%M").to_string();
    assert_eq!(
        stored(&env, "sleep_asleep").await?,
        vec![(hm(at(24, 45)), Some(hm(at(25, 0))), 15.0)]
    );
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

#[tokio::test]
async fn concurrent_pushes_for_the_same_inbox_serialize_retirement_and_insertion() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let stage = |from: &str, to: &str| {
        serde_json::to_vec(&sleep_push(vec![json!({
            "startDate": format!("2026-11-02 {from}:00 +0100"),
            "endDate": format!("2026-11-02 {to}:00 +0100"),
            "value": "Core"
        })]))
    };
    let body1 = stage("01:15", "03:00")?;
    let body2 = stage("01:30", "03:00")?;

    // Warm up the inbox's wearable_source row so the two concurrent pushes race on retirement and
    // insertion rather than on first-time wearable_source creation.
    import(&env, &source, &steps(&[("08:00", 10.0)])).await?;

    let mut tx1 = env.db.pool.begin().await?;
    let first_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx1)
        .await?;
    hae::import_push(&mut tx1, &env.blobs, &source, &body1).await?;

    let pool2 = env.db.pool.clone();
    let blobs2 = env.blobs.clone();
    let source2 = source.clone();
    let second = tokio::spawn(async move {
        let mut tx2 = pool2.begin().await?;
        let out = hae::import_push(&mut tx2, &blobs2, &source2, &body2).await?;
        tx2.commit().await?;
        anyhow::Ok(out)
    });

    // The second push must wait for the first one's inbox lock; a bounded wait, so a missing lock fails
    // the test instead of hanging it.
    let mut waited = false;
    for _ in 0..1000 {
        waited = sqlx::query_scalar(
            "select exists (select 1 from pg_locks l where not l.granted and $1 = any(pg_blocking_pids(l.pid)))",
        )
        .bind(first_pid)
        .fetch_one(&env.db.pool)
        .await?;
        if waited || second.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    tx1.commit().await?;
    let second = second.await?;
    anyhow::ensure!(
        waited,
        "the second push of the inbox did not wait for the first: {second:?}"
    );
    second?;

    assert_eq!(
        stored(&env, "sleep_asleep").await?,
        vec![("11-02 00:30".into(), Some("11-02 02:00".into()), 90.0)]
    );
    assert_eq!(day_total(&env, "sleep_asleep").await?, Some(90.0));
    Ok(())
}

#[tokio::test]
async fn an_unreadable_in_bed_end_marks_in_bed_lossy_and_keeps_asleep() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let night = |asleep: f64, bed: f64, bed_start: &str, bed_end: &str| {
        sleep_push(vec![json!({"date": "2026-11-02 00:00:00 +0100", "totalSleep": asleep,
            "sleepStart": "2026-11-02 01:00:00 +0100", "sleepEnd": "2026-11-02 03:00:00 +0100",
            "inBed": bed, "inBedStart": format!("2026-11-02 {bed_start}:00 +0100"), "inBedEnd": bed_end,
            "source": "Apple Watch de Alex"})])
    };
    import(&env, &source, &night(1.5, 2.0, "01:00", "2026-11-02 03:00:00 +0100")).await?;
    // the time in bed comes back with a start of its own and an end that does not read
    let o = import(&env, &source, &night(1.75, 1.5, "01:30", "unknown")).await?;
    assert_eq!(
        o.problems,
        vec![RunProblem {
            code: "points_skipped".into(),
            message: "bad_point:sleep_analysis x1".into(),
        }]
    );
    // the stored time in bed is not retired by a reading whose length is not known; asleep arrived
    assert_eq!(
        stored(&env, "sleep_in_bed").await?,
        vec![("11-02 00:00".into(), Some("11-02 02:00".into()), 120.0)]
    );
    assert_eq!(
        stored(&env, "sleep_asleep").await?,
        vec![("11-02 00:00".into(), Some("11-02 02:00".into()), 105.0)]
    );
    Ok(())
}

#[tokio::test]
async fn a_sleep_stage_with_its_start_and_end_reads_whatever_the_unit() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let body = json!({"data": {"metrics": [{"name": "sleep_analysis", "units": "s", "data": [
        {"startDate": "2026-11-02 01:00:00 +0100", "endDate": "2026-11-02 01:30:00 +0100", "qty": 1800, "value": "Core"}]}]}});
    let o = import(&env, &source, &body).await?;
    assert_eq!((o.seen, o.new), (1, 1), "{o:?}");
    assert!(o.problems.is_empty(), "{o:?}");
    assert_eq!(
        stored(&env, "sleep_asleep").await?,
        vec![("11-02 00:00".into(), Some("11-02 00:30".into()), 30.0)]
    );
    Ok(())
}

#[tokio::test]
async fn a_late_point_a_retry_left_out_is_decided_again_at_the_next_retry() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let t0 = Utc::now().duration_trunc(Duration::minutes(1))?;
    let at = |h: i64, m: i64| t0 + Duration::hours(h) + Duration::minutes(m);
    let stages = |spans: &[(DateTime<Utc>, DateTime<Utc>)]| {
        let rows: Vec<Value> = spans
            .iter()
            .map(|(from, to)| json!({"startDate": fmt(*from), "endDate": fmt(*to), "value": "Core"}))
            .collect();
        serde_json::to_vec(&sleep_push(rows))
    };
    let mut c = env.db.pool.acquire().await?;
    // an older push stores a stage from 24:00 to 25:00
    hae::import_push_at(
        &mut c,
        &env.blobs,
        &source,
        &stages(&[(at(24, 0), at(25, 0))])?,
        at(1, 0),
    )
    .await?;
    // push A, with its clock behind: a stage over that one and a later one, both refused as ahead
    let a = stages(&[(at(24, 30), at(25, 30)), (at(26, 0), at(26, 30))])?;
    hae::import_push_at(&mut c, &env.blobs, &source, &a, t0).await?;
    // A again: the later stage is written; the first is left out, a stored stage overlaps it
    let first = hae::import_push_at(&mut c, &env.blobs, &source, &a, at(3, 0)).await?;
    assert_eq!((first.seen, first.new, first.duplicate), (2, 1, 0), "{first:?}");
    // a regular push revises the older stage to 23:30-24:15: it no longer overlaps A's first stage
    hae::import_push_at(
        &mut c,
        &env.blobs,
        &source,
        &stages(&[(at(23, 30), at(24, 15))])?,
        at(3, 0),
    )
    .await?;
    // A once more: the stage it left out fills the gap; the one it wrote is a duplicate
    let second = hae::import_push_at(&mut c, &env.blobs, &source, &a, at(4, 0)).await?;
    assert_eq!((second.seen, second.new, second.duplicate), (2, 1, 1), "{second:?}");
    let hm = |t: DateTime<Utc>| t.format("%m-%d %H:%M").to_string();
    assert_eq!(
        stored(&env, "sleep_asleep").await?,
        vec![
            (hm(at(23, 30)), Some(hm(at(24, 15))), 45.0),
            (hm(at(24, 30)), Some(hm(at(25, 30))), 60.0),
            (hm(at(26, 0)), Some(hm(at(26, 30))), 30.0),
        ]
    );
    Ok(())
}

fn skipped(o: &RunOutcome) -> Vec<&str> {
    o.problems.iter().map(|p| p.message.as_str()).collect()
}

#[tokio::test]
async fn a_night_of_no_sleep_needs_no_unit_to_read() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let night = |asleep: f64| {
        json!({"data": {"metrics": [{"name": "sleep_analysis", "units": "s", "data": [
            {"date": "2026-11-02 00:00:00 +0100", "sleepStart": "2026-11-01 23:00:00 +0100",
             "sleepEnd": "2026-11-02 06:00:00 +0100", "totalSleep": asleep, "inBed": 0}]}]}})
    };
    // nothing to convert: an empty sync, whatever the unit
    let o = import(&env, &source, &night(0.0)).await?;
    assert_eq!((o.seen, o.new), (0, 0), "{o:?}");
    assert!(o.problems.is_empty(), "{o:?}");
    // a quantity to convert in a unit we do not know is still lost
    let o = import(&env, &source, &night(25_200.0)).await?;
    assert_eq!(skipped(&o), ["unit:sleep_analysis x1"], "{o:?}");
    Ok(())
}

#[tokio::test]
async fn a_night_without_its_time_asleep_keeps_its_time_in_bed() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let body = sleep_push(vec![json!({"date": "2026-11-02 00:00:00 +0100",
        "sleepStart": "2026-11-01 23:00:00 +0100", "sleepEnd": "2026-11-02 06:00:00 +0100",
        "inBed": 8.0, "inBedStart": "2026-11-01 22:45:00 +0100", "inBedEnd": "2026-11-02 06:45:00 +0100"})]);
    let o = import(&env, &source, &body).await?;
    // the asleep point is lost alone; the time in bed arrives
    assert_eq!((o.seen, o.new), (2, 1), "{o:?}");
    assert_eq!(skipped(&o), ["bad_point:sleep_analysis x1"], "{o:?}");
    assert_eq!(
        stored(&env, "sleep_in_bed").await?,
        vec![("11-01 21:45".into(), Some("11-02 05:45".into()), 480.0)]
    );
    Ok(())
}

#[tokio::test]
async fn a_lost_in_bed_stage_leaves_a_revised_asleep_stage_to_retire_its_old_range() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let stage = |from: &str, to: &str, value: &str| json!({"startDate": format!("2026-11-02 {from}:00 +0100"), "endDate": format!("2026-11-02 {to}:00 +0100"), "value": value});
    import(&env, &source, &sleep_push(vec![stage("01:00", "03:00", "Core")])).await?;
    // the Core stage moves to 01:30, beside an In Bed stage whose end does not read
    let bed = json!({"startDate": "2026-11-02 01:00:00 +0100", "endDate": "unknown", "value": "In Bed"});
    let o = import(&env, &source, &sleep_push(vec![stage("01:30", "03:00", "Core"), bed])).await?;
    assert_eq!(skipped(&o), ["bad_point:sleep_analysis x1"], "{o:?}");
    // only the in-bed metric lost a point: the asleep range is revised, and counts once
    assert_eq!(
        stored(&env, "sleep_asleep").await?,
        vec![("11-02 00:30".into(), Some("11-02 02:00".into()), 90.0)]
    );
    assert_eq!(day_total(&env, "sleep_asleep").await?, Some(90.0));
    Ok(())
}

#[tokio::test]
async fn an_end_before_the_start_loses_the_point_and_retires_nothing() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let energy = |from: &str, to: &str, qty: f64| {
        json!({"data": {"metrics": [{"name": "active_energy", "units": "kcal", "data": [
            {"date": format!("2026-11-02 {from}:00 +0100"), "end": format!("2026-11-02 {to}:00 +0100"), "qty": qty}]}]}})
    };
    import(&env, &source, &energy("10:00", "11:00", 100.0)).await?;
    let o = import(&env, &source, &energy("10:30", "10:00", 50.0)).await?;
    assert_eq!((o.seen, o.new), (1, 0), "{o:?}");
    assert_eq!(skipped(&o), ["bad_point:active_energy x1"], "{o:?}");
    assert_eq!(
        stored(&env, "active_energy").await?,
        vec![("11-02 09:00".into(), Some("11-02 10:00".into()), 100.0)]
    );
    // a sleep stage that ends before it starts is lost too, never stored backwards
    let stage = json!({"startDate": "2026-11-02 02:00:00 +0100", "endDate": "2026-11-02 01:00:00 +0100",
        "qty": 1.0, "value": "Core"});
    let o = import(&env, &source, &sleep_push(vec![stage])).await?;
    assert_eq!(skipped(&o), ["bad_point:sleep_analysis x1"], "{o:?}");
    assert!(stored(&env, "sleep_asleep").await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_late_point_a_retry_wrote_stays_retired_once_a_newer_push_retires_it() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let t0 = Utc::now().duration_trunc(Duration::minutes(1))?;
    let at = |h: i64, m: i64| t0 + Duration::hours(h) + Duration::minutes(m);
    let stages = |spans: &[(DateTime<Utc>, DateTime<Utc>)]| {
        let rows: Vec<Value> = spans
            .iter()
            .map(|(from, to)| json!({"startDate": fmt(*from), "endDate": fmt(*to), "value": "Core"}))
            .collect();
        serde_json::to_vec(&sleep_push(rows))
    };
    let mut c = env.db.pool.acquire().await?;
    hae::import_push_at(
        &mut c,
        &env.blobs,
        &source,
        &stages(&[(at(24, 0), at(25, 0))])?,
        at(1, 0),
    )
    .await?;
    // push A, its clock behind: both stages refused as ahead
    let a = stages(&[(at(24, 30), at(25, 30)), (at(26, 0), at(26, 30))])?;
    hae::import_push_at(&mut c, &env.blobs, &source, &a, t0).await?;
    // A again: the later stage is written, the first is left out (a stored stage overlaps it)
    let first = hae::import_push_at(&mut c, &env.blobs, &source, &a, at(3, 0)).await?;
    assert_eq!((first.seen, first.new), (2, 1), "{first:?}");
    // a fresh push revises that range: two stages around the one A wrote, which it retires
    hae::import_push_at(
        &mut c,
        &env.blobs,
        &source,
        &stages(&[(at(25, 45), at(26, 0)), (at(26, 30), at(26, 45))])?,
        at(3, 0),
    )
    .await?;
    // A once more: the stage it wrote stays retired; the one left out is still left out
    let second = hae::import_push_at(&mut c, &env.blobs, &source, &a, at(4, 0)).await?;
    assert_eq!((second.seen, second.new, second.duplicate), (2, 0, 1), "{second:?}");
    let hm = |t: DateTime<Utc>| t.format("%m-%d %H:%M").to_string();
    assert_eq!(
        stored(&env, "sleep_asleep").await?,
        vec![
            (hm(at(24, 0)), Some(hm(at(25, 0))), 60.0),
            (hm(at(25, 45)), Some(hm(at(26, 0))), 15.0),
            (hm(at(26, 30)), Some(hm(at(26, 45))), 15.0),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn a_late_half_hour_inside_a_newer_hourly_bucket_is_left_out_on_retry() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let t0 = Utc::now().duration_trunc(Duration::hours(1))?;
    let at = |h: i64, m: i64| t0 + Duration::hours(h) + Duration::minutes(m);
    let steps_at = |points: &[(DateTime<Utc>, f64)]| {
        let data: Vec<Value> = points.iter().map(|(t, q)| json!({"date": fmt(*t), "qty": q})).collect();
        serde_json::to_vec(&json!({"data": {"metrics": [{"name": "step_count", "units": "count", "data": data}]}}))
    };
    let mut c = env.db.pool.acquire().await?;
    // push A, its clock behind: a half-hour bucket refused as ahead
    let a = steps_at(&[(at(25, 30), 40.0)])?;
    hae::import_push_at(&mut c, &env.blobs, &source, &a, t0).await?;
    // two hours later the phone sends hourly buckets over that hour
    hae::import_push_at(
        &mut c,
        &env.blobs,
        &source,
        &steps_at(&[(at(25, 0), 100.0), (at(26, 0), 70.0)])?,
        at(2, 0),
    )
    .await?;
    // A again: its half hour lies inside the newer hourly bucket, so it does not come back
    let again = hae::import_push_at(&mut c, &env.blobs, &source, &a, at(3, 0)).await?;
    assert_eq!((again.seen, again.new), (1, 0), "{again:?}");
    let hm = |t: DateTime<Utc>| t.format("%m-%d %H:%M").to_string();
    assert_eq!(
        stored(&env, "steps").await?,
        vec![(hm(at(25, 0)), None, 100.0), (hm(at(26, 0)), None, 70.0)]
    );
    // a late bucket outside the newer coverage is still taken
    let b = steps_at(&[(at(28, 0), 30.0)])?;
    hae::import_push_at(&mut c, &env.blobs, &source, &b, at(2, 0)).await?;
    let late = hae::import_push_at(&mut c, &env.blobs, &source, &b, at(4, 0)).await?;
    assert_eq!((late.seen, late.new), (1, 1), "{late:?}");
    Ok(())
}

/// A dead removal that kept its dedupe key (its unlink failed and rolled back its key release) never
/// blocks a later push that prunes the same body and revives dead removals.
#[tokio::test]
async fn a_dead_removal_with_a_retained_key_never_blocks_a_push_that_prunes_the_same_body() -> R {
    use ownhealth_core::blobs::{REMOVE_UPLOAD_JOB, queue_removal, sha256_of};
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let alex = env.fam.profile("alex");
    let first = json!({"data": {"metrics": [{"name": "step_count", "units": "count", "data": [
        {"date": "2026-11-02 10:00:00 +0100", "qty": 100.0}]}]}});
    let first_bytes = serde_json::to_vec(&first)?;
    let first_sha = sha256_of(&first_bytes);
    let mut c = env.db.pool.acquire().await?;
    hae::import_push(&mut c, &env.blobs, &source, &first_bytes).await?;
    // Age the push body so the next push prunes it, and leave an older dead removal with its dedupe key.
    sqlx::query("update source_item set seen_at = now() - interval '60 days' where source_id = $1")
        .bind(source.id)
        .execute(&mut *c)
        .await?;
    queue_removal(&mut c, env.fam.household_id, alex, &first_sha).await?;
    sqlx::query(
        "update job set state = 'dead', finished_at = now() - interval '2 days' \
         where kind = $1 and payload->>'blob' = $2",
    )
    .bind(REMOVE_UPLOAD_JOB)
    .bind(&first_sha)
    .execute(&mut *c)
    .await?;
    let second = json!({"data": {"metrics": [{"name": "step_count", "units": "count", "data": [
        {"date": "2026-11-02 11:00:00 +0100", "qty": 200.0}]}]}});
    let second_bytes = serde_json::to_vec(&second)?;
    let out = hae::import_push(&mut c, &env.blobs, &source, &second_bytes).await?;
    assert_eq!(out.new, 1, "{out:?}");
    let queued: i64 =
        sqlx::query_scalar("select count(*) from job where kind = $1 and state = 'queued' and payload->>'blob' = $2")
            .bind(REMOVE_UPLOAD_JOB)
            .bind(&first_sha)
            .fetch_one(&mut *c)
            .await?;
    assert!(queued >= 1, "expected queued removal after prune + revival");
    Ok(())
}

/// Whether Alex has a stored copy of `body`.
fn body_stored(env: &Env, body: &[u8]) -> bool {
    let owner = ownhealth_core::blobs::BlobOwner::Profile(env.fam.profile("alex"));
    env.blobs.exists(owner, &ownhealth_core::blobs::sha256_of(body))
}

async fn waiting_removals(env: &Env) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar("select count(*) from job where kind = $1")
        .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
        .fetch_one(&env.db.pool)
        .await?)
}

/// The refusal of a push, as the phone gets it. Any other end is a failure.
fn refusal(pushed: ownhealth_core::Result<RunOutcome>) -> anyhow::Result<String> {
    match pushed {
        Err(ownhealth_core::Error::Invalid(why)) => Ok(why),
        other => anyhow::bail!("not a refused body: {other:?}"),
    }
}

/// A body that is not Health Auto Export JSON is refused and its file goes, each time the phone sends it.
#[tokio::test]
async fn a_push_that_does_not_parse_is_refused_and_leaves_no_file() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let mut c = env.db.pool.acquire().await?;
    let bad: [(&[u8], &str); 3] = [
        (b"<export/>", "not Health Auto Export JSON: the body does not parse"),
        (b"{\"not\": \"hae\"}", "not Health Auto Export JSON: no \"data\" object"),
        (
            b"{\"data\": {\"metrics\": {}}}",
            "not Health Auto Export JSON: \"data.metrics\" must be a list",
        ),
    ];
    for (body, why) in bad {
        for time in ["first", "second"] {
            let got = refusal(hae::import_push(&mut c, &env.blobs, &source, body).await)?;
            assert_eq!(got, why, "the {time} answer");
            let ran = removals(&env).await?;
            assert!(
                !body_stored(&env, body),
                "the {time} push that does not parse left its file"
            );
            assert_eq!(ran, 1, "the {time} push queued its removal");
        }
    }
    let rows: i64 = sqlx::query_scalar("select count(*) from source_item where source_id = $1")
        .bind(source.id)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(rows, 0, "a refused push filed an item");
    // the refusals before the parse still come first, and store nothing
    let unbound = env.source("health_auto_export", None, json!({}), None).await?;
    let got = refusal(hae::import_push(&mut c, &env.blobs, &unbound, bad[0].0).await)?;
    assert!(got.contains("no profile"), "{got}");
    assert_eq!(removals(&env).await?, 0);
    Ok(())
}

/// The removal reads who holds the bytes: a file that a row names stays when a push brings the same bytes
/// and does not parse.
#[tokio::test]
async fn a_push_that_does_not_parse_keeps_a_file_that_a_row_names() -> R {
    use ownhealth_core::documents::{NewDocument, create_document};
    let env = Env::new().await?;
    let alex = env.fam.profile("alex");
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    let body = b"synthetic file of a document";
    let mut tx = env.db.pool.begin().await?;
    let owner = ownhealth_core::blobs::BlobOwner::Profile(alex);
    let (sha, size) = ownhealth_core::arrive::store_bytes(&mut tx, &env.blobs, owner, body.to_vec()).await?;
    create_document(
        &mut tx,
        &NewDocument::upload(
            env.fam.household_id,
            Some(alex),
            &sha,
            "application/octet-stream",
            i64::try_from(size)?,
        ),
    )
    .await?;
    tx.commit().await?;
    let mut c = env.db.pool.acquire().await?;
    refusal(hae::import_push(&mut c, &env.blobs, &source, body).await)?;
    let ran = removals(&env).await?;
    assert!(body_stored(&env, body), "the file of a document went");
    assert_eq!(ran, 1, "a removal looked at the file");
    Ok(())
}

/// The phone gets the refusal of its body also when the removal cannot be queued, and the connection is
/// good for the next request.
#[tokio::test]
async fn a_push_that_does_not_parse_answers_the_same_when_its_removal_cannot_be_queued() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create function refuse_removal() returns trigger language plpgsql as $f$ begin \
         if new.kind = '{}' then raise exception 'injected: no removal'; end if; return new; end $f$",
        ownhealth_core::blobs::REMOVE_UPLOAD_JOB
    )))
    .execute(&env.db.pool)
    .await?;
    sqlx::query("create trigger refuse_removal before insert on job for each row execute function refuse_removal()")
        .execute(&env.db.pool)
        .await?;
    let mut c = env.db.pool.acquire().await?;
    let got = refusal(hae::import_push(&mut c, &env.blobs, &source, b"<export/>").await)?;
    assert_eq!(got, "not Health Auto Export JSON: the body does not parse");
    assert_eq!(waiting_removals(&env).await?, 0, "the injected failure did not run");
    let one: i32 = sqlx::query_scalar("select 1").fetch_one(&mut *c).await?;
    assert_eq!(one, 1);
    Ok(())
}

/// Only a body that does not parse loses its file. After any other error the phone sends the same body
/// again, so nothing is queued.
#[tokio::test]
async fn a_push_that_fails_after_its_parse_queues_no_removal() -> R {
    let env = Env::new().await?;
    let source = env.source("health_auto_export", Some("alex"), json!({}), None).await?;
    sqlx::query(
        "create function fail_samples() returns trigger language plpgsql as $f$ begin \
         raise exception 'injected: no sample'; end $f$",
    )
    .execute(&env.db.pool)
    .await?;
    sqlx::query(
        "create trigger fail_samples before insert on wearable_sample \
         for each statement execute function fail_samples()",
    )
    .execute(&env.db.pool)
    .await?;
    let body = serde_json::to_vec(&push(start() + Duration::hours(3)))?;
    let mut c = env.db.pool.acquire().await?;
    let failed = hae::import_push(&mut c, &env.blobs, &source, &body).await;
    let error = failed.expect_err("a push whose sample write fails imported");
    assert!(error.to_string().contains("injected: no sample"), "{error:?}");
    assert_eq!(waiting_removals(&env).await?, 0, "an error of ours queued a removal");
    assert!(
        body_stored(&env, &body),
        "the file of a push that can be sent again went"
    );
    Ok(())
}
