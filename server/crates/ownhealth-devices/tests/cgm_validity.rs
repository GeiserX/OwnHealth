//! A CGM summary reads wear from the time its readings cover, one stream at a time (devices-01): a
//! sensor change from 5 to 15 minutes, or two complete feeds a minute apart, is full wear, and equal
//! times with different values give the same answer whatever order they were stored in. Synthetic
//! readings for Lucía Rivera.

mod common;

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::{Env, R};
use ownhealth_devices::cgm;
use ownhealth_devices::store::{self, Conflict, Sample};
use uuid::Uuid;

fn day0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).single().unwrap_or_default()
}

/// Readings every `every` minutes from `from` for `days` days, starting `shift` seconds late.
fn feed(from: DateTime<Utc>, days: i64, every: i64, shift: i64, v: f64) -> Vec<(DateTime<Utc>, f64)> {
    (0..days * 1440 / every)
        .map(|i| (from + Duration::minutes(i * every) + Duration::seconds(shift), v))
        .collect()
}

async fn store_feed(env: &Env, profile: Uuid, device: &str, readings: &[(DateTime<Utc>, f64)]) -> anyhow::Result<()> {
    let mut c = env.db.pool.acquire().await?;
    let source = store::device_source(&mut c, profile, "libreview", Some(device), Some(device), None).await?;
    let samples = readings
        .iter()
        .map(|&(t, v)| Sample {
            metric: cgm::METRIC,
            t,
            t_end: None,
            v,
            tz: None,
            source,
        })
        .collect();
    store::write(&mut c, profile, None, samples, Conflict::Keep).await?;
    Ok(())
}

async fn summary(env: &Env, profile: Uuid) -> anyhow::Result<cgm::CgmSummary> {
    let mut c = env.db.pool.acquire().await?;
    Ok(cgm::cgm_summary(&mut c, profile, day0() + Duration::days(14), 14).await?)
}

#[tokio::test]
async fn a_sensor_change_from_five_to_fifteen_minutes_is_full_wear() -> R {
    let env = Env::new().await?;
    let lucia = env.fam.profile("lucia");
    store_feed(&env, lucia, "Sensor A", &feed(day0(), 7, 5, 0, 110.0)).await?;
    store_feed(
        &env,
        lucia,
        "Sensor B",
        &feed(day0() + Duration::days(7), 7, 15, 0, 110.0),
    )
    .await?;
    let s = summary(&env, lucia).await?;
    assert!(s.valid, "{s:?}");
    assert!(s.wear_fraction >= 0.999, "{s:?}");
    assert_eq!(s.in_range_pct, Some(100.0));
    Ok(())
}

#[tokio::test]
async fn two_complete_feeds_a_minute_apart_count_once() -> R {
    let env = Env::new().await?;
    let lucia = env.fam.profile("lucia");
    store_feed(&env, lucia, "Phone uploader", &feed(day0(), 14, 5, 0, 110.0)).await?;
    store_feed(&env, lucia, "Nightscout", &feed(day0(), 14, 5, 60, 110.0)).await?;
    let s = summary(&env, lucia).await?;
    assert!(s.valid, "{s:?}");
    assert!(s.wear_fraction >= 0.999, "{s:?}");
    assert_eq!(s.readings, 14 * 288, "{s:?}");
    Ok(())
}

#[tokio::test]
async fn equal_times_keep_the_preferred_stream_whatever_order_they_were_stored_in() -> R {
    for reversed in [false, true] {
        let env = Env::new().await?;
        let lucia = env.fam.profile("lucia");
        // the watch ranks first by default; the reader's copy disagrees at every instant
        let watch = ("Watch uploader", feed(day0(), 14, 5, 0, 60.0));
        let reader = ("Reader", feed(day0(), 14, 5, 0, 200.0));
        let (first, second) = if reversed { (&reader, &watch) } else { (&watch, &reader) };
        store_feed(&env, lucia, first.0, &first.1).await?;
        store_feed(&env, lucia, second.0, &second.1).await?;
        let s = summary(&env, lucia).await?;
        assert!(s.valid, "{s:?}");
        assert_eq!(
            (s.mean_mg_dl, s.high_pct),
            (Some(60.0), Some(0.0)),
            "reversed {reversed}: {s:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_week_without_readings_is_still_insufficient_wear() -> R {
    let env = Env::new().await?;
    let lucia = env.fam.profile("lucia");
    store_feed(&env, lucia, "Sensor A", &feed(day0(), 7, 5, 0, 110.0)).await?;
    let s = summary(&env, lucia).await?;
    assert!(!s.valid, "{s:?}");
    assert_eq!(s.invalid_reason.as_deref(), Some("insufficient_wear"));
    assert!((s.wear_fraction - 0.5).abs() < 0.01, "{s:?}");
    Ok(())
}
