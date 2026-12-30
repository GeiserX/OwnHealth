//! The Wearables routes say when the source a day shows has data in clearly fewer hours than another
//! source of that day, and say nothing when the stored coverage does not show it.

use axum::body::Body;
use chrono::{DateTime, TimeZone, Utc};
use http::{Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use ownhealth_ingest_structured::wearables;
use serde_json::{Value, json};
use tower::ServiceExt;

type R = anyhow::Result<()>;

struct App {
    _db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    family: Family,
}

async fn app() -> anyhow::Result<App> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?;
    drop(c);
    Ok(App {
        _db: db,
        _dir: dir,
        rt,
        family,
    })
}

async fn get(a: &App, uri: &str) -> anyhow::Result<Value> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    drop(c);
    let req = Request::get(uri)
        .header(header::COOKIE, format!("{COOKIE}={secret}"))
        .body(Body::empty())?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 26).await?;
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(body)
}

fn at(day: u32, hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, day, hour, 0, 0)
        .single()
        .unwrap_or_default()
}

/// A source of Lucía's that reads `metric` every 5 minutes for `hours` hours from 07:00 on a day of November
/// 2026.
async fn read(a: &App, metric: &str, device: &str, day: u32, hours: i64, v: f32) -> anyhow::Result<i16> {
    let p = a.family.profile("lucia");
    let mut c = a.rt.pool.acquire().await?;
    let sid = wearables::source_id(&mut c, p, "apple_health", Some(device), None).await?;
    sqlx::query(
        "insert into wearable_sample (profile_id, metric, t, v, tz_offset_min, source_id) \
         select $1, $2, $3::timestamptz + n * interval '5 minutes', $4, 0, $5 \
         from generate_series(0, $6::int8 * 12 - 1) n",
    )
    .bind(p)
    .bind(metric)
    .bind(at(day, 7))
    .bind(v)
    .bind(sid)
    .bind(hours)
    .execute(&mut *c)
    .await?;
    wearables::recompute_rollups(&mut c, p, None, None).await?;
    Ok(sid)
}

const SUMMARY: &str = "/profiles/lucia/wearables/summary?days=7&as_of=2026-11-07&lang=en";

/// (day, value, source, partial_day) of each day of `metric` with a value, from the summary and from the
/// series.
async fn both(a: &App, metric: &str) -> anyhow::Result<Vec<Vec<Value>>> {
    let summary = get(a, SUMMARY).await?;
    let series = get(
        a,
        &format!("/profiles/lucia/wearables/{metric}?window=P7D&as_of=2026-11-07&lang=en"),
    )
    .await?;
    let row = |day: &Value, p: &Value| {
        json!([
            day.as_str().unwrap_or_default().get(..10),
            p["value"],
            p["source_id"],
            p.get("partial_day")
        ])
    };
    let days = summary["metrics"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["metric"] == metric))
        .cloned()
        .unwrap_or_default();
    Ok(vec![
        days["series"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| !p["value"].is_null())
            .map(|p| row(&p["date"], p))
            .collect(),
        series["points"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| row(&p["t"], p))
            .collect(),
    ])
}

/// On day 5 the watch has 5 hours and the phone 14; on day 6 the watch has 13 and the phone 14, which is
/// no partial day; on day 7 only the watch has data, 4 hours, and nothing shows that the day had more.
#[tokio::test]
async fn a_day_says_when_its_source_covers_less_of_it_than_another() -> R {
    let a = app().await?;
    let watch = read(&a, "hr", "Apple Watch", 5, 5, 70.0).await?;
    read(&a, "hr", "Apple Watch", 6, 13, 71.0).await?;
    read(&a, "hr", "Apple Watch", 7, 4, 72.0).await?;
    let phone = read(&a, "hr", "iPhone", 5, 14, 80.0).await?;
    read(&a, "hr", "iPhone", 6, 14, 81.0).await?;
    let partial = json!({"hours_with_data": 5, "other_source_id": phone, "other_device": "iPhone",
                         "other_hours_with_data": 14, "gaps": [{"from": "12:00", "to": "21:00"}]});
    let want = vec![
        json!(["2026-11-05", 70.0, watch, partial]),
        json!(["2026-11-06", 71.0, watch, null]),
        json!(["2026-11-07", 72.0, watch, null]),
    ];
    for got in both(&a, "hr").await? {
        assert_eq!(got, want);
    }
    // the person prefers the phone: its values, its source, and no partial day left
    let mut c = a.rt.pool.acquire().await?;
    wearables::set_priority(&mut c, a.family.profile("lucia"), "hr", &[phone, watch]).await?;
    drop(c);
    let want = vec![
        json!(["2026-11-05", 80.0, phone, null]),
        json!(["2026-11-06", 81.0, phone, null]),
        json!(["2026-11-07", 72.0, watch, null]),
    ];
    for got in both(&a, "hr").await? {
        assert_eq!(got, want);
    }
    // an hour bucket has no day to be part of
    let hours = get(
        &a,
        "/profiles/lucia/wearables/hr?window=P7D&resolution=hour&as_of=2026-11-07",
    )
    .await?;
    assert!(!hours.to_string().contains("partial_day"), "{hours}");
    Ok(())
}

/// Steps come only when somebody walks, so the same two devices make no day of steps partial.
#[tokio::test]
async fn a_day_of_steps_is_never_partial() -> R {
    let a = app().await?;
    let watch = read(&a, "steps", "Apple Watch", 5, 5, 10.0).await?;
    read(&a, "steps", "iPhone", 5, 14, 10.0).await?;
    for got in both(&a, "steps").await? {
        assert_eq!(got, vec![json!(["2026-11-05", 600.0, watch, null])]);
    }
    Ok(())
}
