//! Lane C routes (`tests/imports/test_records_api.py`, the wearables cases): the summary and one
//! metric's series, on a synthetic Apple Health export of Lucía's.

use std::collections::BTreeSet;
use std::io::Cursor;

use axum::body::Body;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use http::{Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::testing::TestDb;
use ownhealth_ingest_structured::apple_health::import_apple_health;
use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
use serde_json::Value;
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
    Ok(App {
        _db: db,
        _dir: dir,
        rt,
        family,
    })
}

async fn get(a: &App, who: &str, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user(who), None, None, "passkey").await?;
    let req = Request::get(uri)
        .header(header::COOKIE, format!("{COOKIE}={secret}"))
        .body(Body::empty())?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 26).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

async fn import_lucia(a: &App) -> R {
    let spec = ExportSpec {
        days: 40,
        end: NaiveDate::from_ymd_opt(2026, 11, 7).unwrap_or_default(),
        birth_date: NaiveDate::from_ymd_opt(2017, 6, 21).unwrap_or_default(),
        first_name: "Lucía".into(),
        ..ExportSpec::default()
    };
    let mut buf = Cursor::new(Vec::new());
    write_export_to(&mut buf, &spec)?;
    let data = buf.into_inner();
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &data)?;
    let mut tx = a.rt.pool.begin().await?;
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("export.zip"),
            ..NewDocument::upload(
                a.family.household_id,
                Some(a.family.profile("lucia")),
                &sha,
                "application/zip",
                data.len() as i64,
            )
        },
    )
    .await?;
    import_apple_health(&mut tx, &a.rt.blobs, doc.id).await?;
    tx.commit().await?;
    Ok(())
}

fn round1(x: f64) -> f64 {
    format!("{x:.1}").parse().unwrap_or(x)
}

#[tokio::test]
async fn wearables_summary_and_series() -> R {
    let a = app().await?;
    import_lucia(&a).await?;
    let (s, body) = get(
        &a,
        "sam",
        "/profiles/lucia/wearables/summary?as_of=2026-11-07&days=30&lang=en",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let metrics = body["metrics"].as_array().cloned().unwrap_or_default();
    let names: Vec<&str> = metrics.iter().filter_map(|m| m["metric"].as_str()).collect();
    assert_eq!(names[..4], ["sleep_asleep", "hrv_sdnn", "hr_resting", "steps"]);
    let by = |k: &str| metrics.iter().find(|m| m["metric"] == k).cloned().unwrap_or_default();
    let steps = by("steps");
    assert_eq!(
        (&steps["label"], &steps["source"]),
        (&Value::from("Steps"), &Value::from("Apple Watch"))
    );
    let series = steps["series"].as_array().cloned().unwrap_or_default();
    assert_eq!(series.len(), 30);
    assert_eq!(series[29]["date"], "2026-11-07");
    assert_eq!(steps["latest"], series[29]["value"]);
    let total: f64 = series.iter().map(|p| p["value"].as_f64().unwrap_or_default()).sum();
    assert_eq!(steps["avg_30d"].as_f64(), Some(round1(total / 30.0)));
    assert_eq!(by("hr_resting")["coverage_pct"].as_f64(), Some(100.0));
    let devices: BTreeSet<&str> = body["devices"]
        .as_array()
        .map(|d| d.iter().filter_map(|x| x["device"].as_str()).collect())
        .unwrap_or_default();
    assert_eq!(devices, BTreeSet::from(["Apple Watch", "iPhone"]));
    let (_, es) = get(&a, "sam", "/profiles/lucia/wearables/summary?as_of=2026-11-07").await?;
    assert_eq!(es["metrics"][0]["label"], "Duración del sueño");
    let (_, r) = get(&a, "sam", "/profiles/lucia/wearables/steps?window=P7D&as_of=2026-11-07").await?;
    let pts = r["points"].as_array().cloned().unwrap_or_default();
    let devs: BTreeSet<&str> = pts.iter().filter_map(|p| p["device"].as_str()).collect();
    assert_eq!(pts.len(), 7);
    assert_eq!(devs, BTreeSet::from(["Apple Watch"]));
    assert_eq!(r["priority"].as_array().map(Vec::len), Some(2));
    let (_, hourly) = get(
        &a,
        "sam",
        "/profiles/lucia/wearables/steps?window=P1D&resolution=hour&as_of=2026-11-07",
    )
    .await?;
    let hourly = hourly["points"].as_array().cloned().unwrap_or_default();
    assert_eq!(hourly.len(), 16);
    let t0 = DateTime::parse_from_rfc3339(hourly[0]["t"].as_str().unwrap_or_default())?;
    assert_eq!(
        t0,
        Utc.with_ymd_and_hms(2026, 11, 7, 6, 0, 0).single().unwrap_or_default()
    );
    let (s, _) = get(&a, "sam", "/profiles/lucia/wearables/steps?window=P1Y&resolution=hour").await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    // a viewer without read:wearables
    let (s, _) = get(&a, "alex", "/profiles/sam/wearables/summary").await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let n: i64 =
        sqlx::query_scalar("select count(*) from audit_event where profile_id = $1 and tool like 'wearables.%'")
            .bind(a.family.profile("lucia"))
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(n, 4); // the refused hourly request read nothing
    Ok(())
}

/// A source with no samples left (its export retracted) is not a device the person still has data from.
#[tokio::test]
async fn a_source_with_no_samples_is_not_listed() -> R {
    let a = app().await?;
    import_lucia(&a).await?;
    // a source with no samples left (its export retracted) is not listed
    sqlx::query("insert into wearable_source (profile_id, provider, device) values ($1, 'gadgetbridge', 'Band')")
        .bind(a.family.profile("lucia"))
        .execute(&a.rt.pool)
        .await?;
    let (s, again) = get(
        &a,
        "sam",
        "/profiles/lucia/wearables/summary?as_of=2026-11-07&days=30&lang=en",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{again}");
    assert_eq!(
        again["devices"].as_array().map(Vec::len),
        Some(2),
        "{}",
        again["devices"]
    );
    Ok(())
}

#[tokio::test]
async fn a_wearables_window_too_large_for_the_calendar_is_capped() -> R {
    let a = app().await?;
    let (s, body) = get(
        &a,
        "sam",
        "/profiles/lucia/wearables/steps?window=P9999Y&as_of=2026-11-07",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let (s, body) = get(
        &a,
        "sam",
        "/profiles/lucia/wearables/steps?window=P30D&as_of=0001-01-02",
    )
    .await?;
    assert_eq!(
        (s, &body["detail"]["code"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &Value::from("bad_input")),
        "{body}"
    );
    Ok(())
}

/// One wearable_source of Lucía's (made once) with daily rollups of `metric` on the given days of
/// November 2026.
async fn rollup_days(a: &App, provider: &str, device: &str, metric: &str, days: &[u32], v: f32) -> anyhow::Result<i16> {
    let pid = a.family.profile("lucia");
    let sid: i16 = sqlx::query_scalar(
        "with s as (insert into wearable_source (profile_id, provider, device) values ($1, $2, $3) \
         on conflict do nothing returning id) select id from s union all \
         select id from wearable_source where profile_id = $1 and provider = $2 and device = $3 limit 1",
    )
    .bind(pid)
    .bind(provider)
    .bind(device)
    .fetch_one(&a.rt.pool)
    .await?;
    for d in days {
        sqlx::query(
            "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
             v_p10, v_p50, v_p90, coverage) values ($1, $2, $3, 'day', $4, 1, $5, $5, $5, $5, $5, $5, $5, 1)",
        )
        .bind(pid)
        .bind(metric)
        .bind(sid)
        .bind(Utc.with_ymd_and_hms(2026, 11, *d, 0, 0, 0).single().unwrap_or_default())
        .bind(v)
        .execute(&a.rt.pool)
        .await?;
    }
    Ok(sid)
}

fn devices_of(body: &Value) -> Vec<String> {
    body["points"]
        .as_array()
        .map(|p| {
            p.iter()
                .filter_map(|x| x["device"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Two vendors measure rMSSD on alternate days: the series is one vendor's (the same count of days,
/// so the one with the newest day), and names the other.
#[tokio::test]
async fn an_hrv_series_takes_one_vendor_and_names_the_rest() -> R {
    let a = app().await?;
    let odd = [1, 3, 5, 7, 9];
    let even = [2, 4, 6, 8, 10];
    let oura = rollup_days(&a, "oura", "Oura Ring", "hrv_rmssd", &odd, 48.0).await?;
    rollup_days(&a, "whoop", "Whoop 4.0", "hrv_rmssd", &even, 71.0).await?;
    let uri = "/profiles/lucia/wearables/hrv_rmssd?window=P30D&as_of=2026-11-12";
    let (s, body) = get(&a, "sam", &format!("{uri}&lang=en")).await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(devices_of(&body), vec!["Whoop 4.0"; 5], "{body}");
    let note = body["limitations"][0].as_str().unwrap_or_default();
    assert!(note.contains("Oura Ring") && note.contains("Whoop 4.0"), "{body}");
    let (_, es) = get(&a, "sam", &format!("{uri}&lang=es")).await?;
    let nota = es["limitations"][0].as_str().unwrap_or_default();
    assert!(nota.contains("VFC") && nota.contains("Oura Ring"), "{es}");
    // the person's own order picks the vendor
    let mut c = a.rt.pool.acquire().await?;
    ownhealth_ingest_structured::wearables::set_priority(&mut c, a.family.profile("lucia"), "hrv_rmssd", &[oura])
        .await?;
    let (_, body) = get(&a, "sam", uri).await?;
    assert_eq!(devices_of(&body), vec!["Oura Ring"; 5], "{body}");
    Ok(())
}

/// Other metrics still fill each day from the best source that has it, with no note.
#[tokio::test]
async fn other_metrics_still_mix_sources_day_by_day() -> R {
    let a = app().await?;
    rollup_days(&a, "oura", "Oura Ring", "hr_resting", &[1, 3], 55.0).await?;
    rollup_days(&a, "whoop", "Whoop 4.0", "hr_resting", &[2, 4], 58.0).await?;
    let (s, body) = get(
        &a,
        "sam",
        "/profiles/lucia/wearables/hr_resting?window=P30D&as_of=2026-11-12",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        devices_of(&body),
        ["Oura Ring", "Whoop 4.0", "Oura Ring", "Whoop 4.0"],
        "{body}"
    );
    assert!(body.get("limitations").is_none(), "{body}");
    Ok(())
}

/// Two vendors of the same default rank: the one with more points in the window wins, not the one
/// connected first. An explicit order still wins.
#[tokio::test]
async fn an_hrv_tie_goes_to_the_source_with_more_points() -> R {
    let a = app().await?;
    let oura = rollup_days(&a, "oura", "Oura Ring", "hrv_rmssd", &[1], 48.0).await?;
    let rest: Vec<u32> = (2..=30).collect();
    rollup_days(&a, "whoop", "Whoop 4.0", "hrv_rmssd", &rest, 71.0).await?;
    let uri = "/profiles/lucia/wearables/hrv_rmssd?window=P30D&as_of=2026-11-30&lang=en";
    let (s, body) = get(&a, "sam", uri).await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(devices_of(&body), vec!["Whoop 4.0"; 29], "{body}");
    let mut c = a.rt.pool.acquire().await?;
    ownhealth_ingest_structured::wearables::set_priority(&mut c, a.family.profile("lucia"), "hrv_rmssd", &[oura])
        .await?;
    let (_, body) = get(&a, "sam", uri).await?;
    assert_eq!(devices_of(&body), vec!["Oura Ring"], "{body}");
    Ok(())
}

/// The summary the Wearables page reads carries the same note on the HRV entry, and only there.
#[tokio::test]
async fn the_summary_names_the_hrv_vendor_left_out() -> R {
    let a = app().await?;
    rollup_days(&a, "oura", "Oura Ring", "hrv_rmssd", &[1, 3, 5, 7, 9], 48.0).await?;
    rollup_days(&a, "whoop", "Whoop 4.0", "hrv_rmssd", &[2, 4, 6, 8, 10], 71.0).await?;
    rollup_days(&a, "oura", "Oura Ring", "hr_resting", &[1, 3], 55.0).await?;
    rollup_days(&a, "whoop", "Whoop 4.0", "hr_resting", &[2, 4], 58.0).await?;
    let (s, body) = get(
        &a,
        "sam",
        "/profiles/lucia/wearables/summary?days=30&as_of=2026-11-12&lang=en",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let entry = |m: &str| {
        body["metrics"]
            .as_array()
            .and_then(|a| a.iter().find(|x| x["metric"] == m))
            .cloned()
            .unwrap_or_default()
    };
    let note = entry("hrv_rmssd")["limitations"][0]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(note.contains("Oura Ring") && note.contains("Whoop 4.0"), "{body}");
    assert!(entry("hr_resting").get("limitations").is_none(), "{body}");
    Ok(())
}

/// A `lang` the registry does not hold is refused; an empty one counts as absent, as on every REST
/// route.
#[tokio::test]
async fn a_lang_outside_the_registry_is_refused_and_an_empty_one_reads_the_default() -> R {
    let a = app().await?;
    for uri in [
        "/profiles/lucia/wearables/summary?as_of=2026-11-07",
        "/profiles/lucia/wearables/steps?window=P30D&as_of=2026-11-07",
    ] {
        let (s, b) = get(&a, "sam", &format!("{uri}&lang=xx")).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {b}");
        assert_eq!(b["detail"][0]["type"], "literal_error", "{b}");
        let (s, b) = get(&a, "sam", &format!("{uri}&lang=")).await?;
        assert_eq!(s, StatusCode::OK, "{uri}: {b}");
    }
    Ok(())
}

/// The provider policy keeps Oura and a native Dexcom sensor from agents, the rule pack and the
/// calculators (data/connectors/providers.yaml), never from the person: the Wearables page's summary
/// and series still read every provider.
#[tokio::test]
async fn the_wearables_page_reads_the_providers_agents_never_see() -> R {
    let a = app().await?;
    let days: Vec<u32> = (1..=10).collect();
    rollup_days(&a, "oura", "Oura Ring", "hr_resting", &days, 48.0).await?;
    rollup_days(&a, "dexcom", "Dexcom G7", "glucose_cgm", &days, 140.0).await?;
    let (s, body) = get(&a, "sam", "/profiles/lucia/wearables/summary?days=30&as_of=2026-11-12").await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let entry = |m: &str| {
        body["metrics"]
            .as_array()
            .and_then(|a| a.iter().find(|e| e["metric"] == m))
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(entry("hr_resting")["source"], "Oura Ring", "{body}");
    assert_eq!(entry("hr_resting")["latest"], 48.0, "{body}");
    assert_eq!(entry("glucose_cgm")["source"], "Dexcom G7", "{body}");
    for (metric, device) in [("hr_resting", "Oura Ring"), ("glucose_cgm", "Dexcom G7")] {
        let (s, one) = get(
            &a,
            "sam",
            &format!("/profiles/lucia/wearables/{metric}?window=P30D&as_of=2026-11-12"),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{one}");
        assert_eq!(devices_of(&one), vec![device; 10], "{one}");
    }
    Ok(())
}

const DAILY_CSV: &str = concat!(
    "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n",
    "2026-03-29,hrv_rmssd,median,38.5,ms,Sample phone,apple_health,rmssd,2,0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef,Europe/Madrid,day,0.5,8,false\n",
    "2026-03-30,hrv_rmssd,median,null,ms,Sample phone,apple_health,rmssd,2,0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef,Europe/Madrid,day,null,null,false\n",
);

async fn daily_csv(a: &App, endpoint: &str, csv: &str, preview: Option<&Value>) -> anyhow::Result<(StatusCode, Value)> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    let req = Request::post(format!("/profiles/lucia/wearables/derived/{endpoint}"))
        .header(header::COOKIE, format!("{COOKIE}={secret}"))
        .header(header::ORIGIN, a.rt.settings.base_url.as_str())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"filename": "sample.csv", "csv": csv, "checksum": preview}).to_string(),
        ))?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 26).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

#[tokio::test]
async fn derived_csv_preview_is_read_only_and_retains_local_days() -> R {
    let a = app().await?;
    let (status, preview) = daily_csv(&a, "preview", DAILY_CSV, None).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["missing"], 1);
    assert_eq!(preview["series"][0]["unit"], "ms");
    assert_eq!(preview["days"][0]["ends_at"], "2026-03-29T22:00:00Z");
    let documents: i64 = sqlx::query_scalar("select count(*) from document")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(documents, 0);
    Ok(())
}

#[tokio::test]
async fn derived_csv_import_is_idempotent_and_stays_out_of_native_rollups() -> R {
    let a = app().await?;
    let (_, preview) = daily_csv(&a, "preview", DAILY_CSV, None).await?;
    let (status, saved) = daily_csv(&a, "import", DAILY_CSV, Some(&preview["checksum"])).await?;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (_, repeated) = daily_csv(&a, "import", DAILY_CSV, Some(&preview["checksum"])).await?;
    assert_eq!(saved, repeated);
    let changed = DAILY_CSV.replace("38.5", "39.5");
    let (_, reviewed) = daily_csv(&a, "preview", &changed, None).await?;
    let (status, _) = daily_csv(&a, "import", &changed, Some(&reviewed["checksum"])).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, catalog) = get(&a, "sam", "/profiles/lucia/wearables/derived").await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(catalog[0]["source"], "Sample phone");
    let uri = format!(
        "/profiles/lucia/wearables/derived/{}?metric=hrv_rmssd&statistic=median&from=2026-03-29&to=2026-03-30",
        saved["id"].as_str().unwrap_or_default()
    );
    let (status, series) = get(&a, "sam", &uri).await?;
    assert_eq!(status, StatusCode::OK, "{series}");
    assert_eq!(series["items"][0]["value"], 38.5);
    assert_eq!(series["items"][0]["row"], 2);
    assert!(series["items"][1]["value"].is_null());
    let (_, native) = get(&a, "sam", "/profiles/lucia/wearables/summary").await?;
    assert_eq!(native["metrics"], serde_json::json!([]));
    assert_eq!(native["devices"], serde_json::json!([]));
    let series_id = saved["id"].as_str().expect("imported series");
    let (status, _) = get(
        &a,
        "sam",
        &format!("/profiles/carmen/wearables/derived/{series_id}?from=invalid"),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(
        &a,
        "sam",
        &format!("/profiles/lucia/wearables/derived/{series_id}?from=invalid"),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

#[tokio::test]
async fn derived_series_window_defaults_to_today_in_the_series_zone() -> R {
    let a = app().await?;
    let now = Utc::now();
    // Pick the zone whose date differs from UTC's right now. Kiritimati (+14) differs from 10:00
    // UTC and Pago Pago (-11) until 11:00 UTC, so splitting at 10:30 leaves 30 minutes either side.
    // Both zones keep one fixed offset all year.
    let (zone, hours) = if chrono::Timelike::num_seconds_from_midnight(&now) >= 10 * 3600 + 1800 {
        ("Pacific/Kiritimati", 14)
    } else {
        ("Pacific/Pago_Pago", -11)
    };
    let offset = chrono::FixedOffset::east_opt(hours * 3600).expect("valid offset");
    let local = now.with_timezone(&offset).date_naive();
    let utc = now.date_naive();
    assert_ne!(local, utc, "the test zone must disagree with UTC");
    let csv = DAILY_CSV
        .replace("2026-03-29", &local.to_string())
        .replace("2026-03-30", &utc.to_string())
        .replace("Europe/Madrid", zone);
    let (status, preview) = daily_csv(&a, "preview", &csv, None).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let (_, saved) = daily_csv(&a, "import", &csv, Some(&preview["checksum"])).await?;
    let uri = format!(
        "/profiles/lucia/wearables/derived/{}?metric=hrv_rmssd&statistic=median",
        saved["id"].as_str().expect("imported series")
    );
    let (status, series) = get(&a, "sam", &uri).await?;
    assert_eq!(status, StatusCode::OK, "{series}");
    let dates: Vec<_> = series["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|i| i["date"].as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(dates.last(), Some(&local.to_string()), "{series}");
    assert!(
        dates.iter().all(|d| d.as_str() <= local.to_string().as_str()),
        "{series}"
    );
    Ok(())
}

#[tokio::test]
async fn derived_csv_compares_different_hrv_methods_on_the_same_dates() -> R {
    let a = app().await?;
    import_lucia(&a).await?;
    let csv = DAILY_CSV
        .replace("2026-03-29", "2026-11-06")
        .replace("2026-03-30", "2026-11-07");
    let (status, preview) = daily_csv(&a, "preview", &csv, None).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let (_, saved) = daily_csv(&a, "import", &csv, Some(&preview["checksum"])).await?;
    let (_, native) = get(&a, "sam", "/profiles/lucia/wearables/summary?as_of=2026-11-07").await?;
    let watch = native["devices"]
        .as_array()
        .and_then(|rows| rows.iter().find(|d| d["device"] == "Apple Watch"));
    let watch_id = watch
        .and_then(|row| row["source_id"].as_i64())
        .expect("synthetic watch");
    let series_id = saved["id"].as_str().expect("imported series");
    let base = format!(
        "/profiles/lucia/wearables/derived/{series_id}?metric=hrv_rmssd&statistic=median&from=2026-11-06&to=2026-11-07&device={watch_id}"
    );
    let (status, comparison) = get(&a, "sam", &format!("{base}&device_metric=hrv_sdnn")).await?;
    assert_eq!(status, StatusCode::OK, "{comparison}");
    assert_eq!(comparison["items"][0]["value"], 38.5);
    assert!(comparison["device"][0]["value"].is_number());
    let (status, _) = get(&a, "sam", &format!("{base}&device_metric=steps")).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    Ok(())
}

fn metric_entry(body: &Value, m: &str) -> Value {
    body["metrics"]
        .as_array()
        .and_then(|a| a.iter().find(|e| e["metric"] == m))
        .cloned()
        .unwrap_or(Value::Null)
}

/// The 30-day mean is the mean of the 30 days to `as_of`, whatever window the page shows (devices-24).
#[tokio::test]
async fn the_30_day_mean_does_not_change_with_the_window_shown() -> R {
    let a = app().await?;
    let early: Vec<u32> = (1..=23).collect();
    rollup_days(&a, "oura", "Oura Ring", "hr_resting", &early, 50.0).await?;
    rollup_days(
        &a,
        "oura",
        "Oura Ring",
        "hr_resting",
        &[24, 25, 26, 27, 28, 29, 30],
        80.0,
    )
    .await?;
    for days in [7, 30, 90] {
        let (s, body) = get(
            &a,
            "sam",
            &format!("/profiles/lucia/wearables/summary?days={days}&as_of=2026-11-30"),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{body}");
        let hr = metric_entry(&body, "hr_resting");
        assert_eq!(
            (hr["avg_30d"].as_f64(), hr["avg_30d_days"].as_i64()),
            (Some(57.0), Some(30)),
            "days={days}: {hr}"
        );
    }
    Ok(())
}

/// HRV picks one device for each window. The chart and its note follow that window, but the mean
/// always uses the winner of the 30-day window.
#[tokio::test]
async fn the_hrv_chart_and_mean_choose_their_sources_in_their_own_windows() -> R {
    let a = app().await?;
    rollup_days(&a, "oura", "Ring", "hrv_rmssd", &[1, 2, 3, 4, 5], 44.0).await?;
    rollup_days(&a, "whoop", "Strap", "hrv_rmssd", &[6, 7, 8, 9], 55.0).await?;
    rollup_days(&a, "gadgetbridge", "Band", "hrv_rmssd", &[28, 29, 30], 66.0).await?;
    for (days, source) in [(7, "Band"), (30, "Strap"), (90, "Ring")] {
        let (s, body) = get(
            &a,
            "sam",
            &format!("/profiles/lucia/wearables/summary?days={days}&as_of=2026-12-04"),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{body}");
        let hrv = metric_entry(&body, "hrv_rmssd");
        assert_eq!(hrv["source"], source, "days={days}: {hrv}");
        assert_eq!(hrv["avg_30d"], 55.0, "days={days}: {hrv}");
        assert_eq!(hrv["avg_30d_days"], 4, "days={days}: {hrv}");
    }
    Ok(())
}

/// A metric measured by one device and then another names each day's device and both sources; it
/// never names one device for the whole window (devices-25).
#[tokio::test]
async fn a_device_switch_is_named_day_by_day() -> R {
    let a = app().await?;
    let first: Vec<u32> = (1..=10).collect();
    let then: Vec<u32> = (11..=20).collect();
    let oura = rollup_days(&a, "oura", "Oura Ring", "hr_resting", &first, 55.0).await?;
    let whoop = rollup_days(&a, "whoop", "Whoop 4.0", "hr_resting", &then, 58.0).await?;
    let (s, body) = get(&a, "sam", "/profiles/lucia/wearables/summary?days=30&as_of=2026-11-30").await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let hr = metric_entry(&body, "hr_resting");
    assert_eq!(hr["source"], Value::Null, "{hr}");
    assert_eq!(
        hr["sources"],
        serde_json::json!([
            {"source_id": oura, "device": "Oura Ring", "days": 10},
            {"source_id": whoop, "device": "Whoop 4.0", "days": 10},
        ]),
        "{hr}"
    );
    let series = hr["series"].as_array().cloned().unwrap_or_default();
    let day = |d: usize| (series[d - 1]["device"].clone(), series[d - 1]["source_id"].clone());
    assert_eq!(day(1), (Value::from("Oura Ring"), Value::from(oura)));
    assert_eq!(day(11), (Value::from("Whoop 4.0"), Value::from(whoop)));
    assert_eq!(day(25), (Value::Null, Value::Null));
    Ok(())
}

/// A metric with no value in the window shown is still listed, with its newest earlier value, so a
/// short window never hides a metric the person has (devices-26).
#[tokio::test]
async fn a_metric_with_only_older_values_is_still_listed() -> R {
    let a = app().await?;
    rollup_days(&a, "withings", "Body+", "weight", &[1, 2, 3], 61.5).await?;
    let (s, body) = get(&a, "sam", "/profiles/lucia/wearables/summary?days=7&as_of=2026-11-30").await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let weight = metric_entry(&body, "weight");
    assert_eq!(
        (&weight["latest"], &weight["latest_date"]),
        (&Value::from(61.5), &Value::from("2026-11-03")),
        "{body}"
    );
    assert!(
        weight["series"]
            .as_array()
            .is_some_and(|s| s.iter().all(|p| p["value"].is_null())),
        "{weight}"
    );
    Ok(())
}

/// A summary as of an earlier day shows each device's newest sample up to that day, never a later
/// one (devices-17).
#[tokio::test]
async fn a_summary_as_of_an_earlier_day_shows_that_days_newest_sample() -> R {
    let a = app().await?;
    import_lucia(&a).await?;
    let (s, body) = get(&a, "sam", "/profiles/lucia/wearables/summary?days=7&as_of=2026-11-03").await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let lasts: Vec<&str> = body["devices"]
        .as_array()
        .map(|d| d.iter().filter_map(|x| x["last_sample"].as_str()).collect())
        .unwrap_or_default();
    assert!(!lasts.is_empty(), "{body}");
    // a night that starts on the 3rd may end on the morning of the 4th; nothing of the 5th onwards shows
    for last in lasts {
        let t = DateTime::parse_from_rfc3339(last)?;
        assert!(
            t < Utc.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).single().unwrap_or_default(),
            "{last}: {body}"
        );
    }
    Ok(())
}

/// The device list as of a day keeps a sample the chart puts on that local day, even when its UTC
/// instant is already the next day; a sample of the next local day stays out.
#[tokio::test]
async fn a_summary_as_of_a_day_keeps_that_local_days_late_samples() -> R {
    let a = app().await?;
    let pid = a.family.profile("lucia");
    // 23:30 on the 3rd at UTC-05:00 is 04:30Z on the 4th; with no offset the same instant is the 4th
    let late = Utc.with_ymd_and_hms(2026, 11, 4, 4, 30, 0).single().unwrap_or_default();
    for (device, off) in [("West Band", Some(-300i16)), ("UTC Band", None)] {
        let sid = rollup_days(&a, "gadgetbridge", device, "hr_resting", &[], 0.0).await?;
        sqlx::query(
            "insert into wearable_sample (profile_id, metric, t, v, tz_offset_min, source_id) \
             values ($1, 'hr_resting', $2, 58, $3, $4)",
        )
        .bind(pid)
        .bind(late)
        .bind(off)
        .bind(sid)
        .execute(&a.rt.pool)
        .await?;
    }
    let (s, body) = get(&a, "sam", "/profiles/lucia/wearables/summary?days=7&as_of=2026-11-03").await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let listed: Vec<(String, String)> = body["devices"]
        .as_array()
        .map(|d| {
            d.iter()
                .filter_map(|x| {
                    Some((
                        x["device"].as_str()?.to_string(),
                        x["last_sample"].as_str()?.to_string(),
                    ))
                })
                .filter(|(d, _)| d.ends_with(" Band"))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(listed.len(), 1, "{body}");
    assert_eq!(listed[0].0, "West Band", "{body}");
    assert_eq!(DateTime::parse_from_rfc3339(&listed[0].1)?, late, "{body}");
    Ok(())
}

async fn import_daily(a: &App, csv: &str) -> anyhow::Result<(StatusCode, Value)> {
    let (status, preview) = daily_csv(a, "preview", csv, None).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    daily_csv(a, "import", csv, Some(&preview["checksum"])).await
}

async fn daily_document_sha(a: &App) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar(
        "select encode(d.blob_sha256, 'hex') from wearable_derivation w join document d on d.id = w.document_id",
    )
    .fetch_one(&a.rt.pool)
    .await?)
}

#[tokio::test]
async fn derived_csv_retry_takes_no_new_source_id() -> R {
    let a = app().await?;
    let (status, saved) = import_daily(&a, DAILY_CSV).await?;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let last = || async {
        sqlx::query_scalar::<_, Option<i64>>(
            "select pg_sequence_last_value(pg_get_serial_sequence('wearable_source', 'id')::regclass)",
        )
        .fetch_one(&a.rt.pool)
        .await
    };
    let before = last().await?;
    for _ in 0..3 {
        let (status, repeated) = import_daily(&a, DAILY_CSV).await?;
        assert_eq!((status, &repeated), (StatusCode::OK, &saved));
    }
    assert_eq!(last().await?, before, "a retry used up wearable source ids");
    Ok(())
}

#[tokio::test]
async fn derived_csv_retry_stores_a_missing_original_again() -> R {
    use ownhealth_core::blobs::BlobOwner;
    let a = app().await?;
    let (status, saved) = import_daily(&a, DAILY_CSV).await?;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let owner = BlobOwner::Profile(a.family.profile("lucia"));
    let sha = daily_document_sha(&a).await?;
    assert!(a.rt.blobs.exists(owner, &sha));
    assert!(a.rt.blobs.delete(owner, &sha)?);
    let (status, repeated) = import_daily(&a, DAILY_CSV).await?;
    assert_eq!((status, &repeated), (StatusCode::OK, &saved));
    assert!(
        a.rt.blobs.exists(owner, &sha),
        "the retry answered without the original"
    );
    assert_eq!(a.rt.blobs.get_bytes(owner, &sha)?, DAILY_CSV.as_bytes());
    Ok(())
}

#[tokio::test]
async fn derived_csv_import_that_fails_to_commit_leaves_no_original() -> R {
    use ownhealth_core::blobs::BlobOwner;
    let a = app().await?;
    sqlx::raw_sql(
        "create function fail_daily_commit() returns trigger language plpgsql as $$
         begin raise exception 'forced daily import rollback' using errcode = 'check_violation'; end;
         $$;
         create constraint trigger fail_daily_commit after insert on wearable_derivation
         deferrable initially deferred for each row execute function fail_daily_commit()",
    )
    .execute(&a.rt.pool)
    .await?;
    let (status, body) = import_daily(&a, DAILY_CSV).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let documents: i64 = sqlx::query_scalar("select count(*) from document")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(documents, 0);
    let sha: String = {
        use sha2::{Digest, Sha256};
        Sha256::digest(DAILY_CSV.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let owner = BlobOwner::Profile(a.family.profile("lucia"));
    assert!(
        !a.rt.blobs.exists(owner, &sha),
        "the rolled-back import left its original"
    );
    let cleanup: i64 = sqlx::query_scalar("select count(*) from job where kind = 'blobs.settle_reviewed'")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(cleanup, 0, "the request settled its own staged file");
    assert!(
        std::fs::read_dir(a.rt.settings.blobs_path().join("tmp"))?
            .filter_map(Result::ok)
            .all(|entry| !entry.file_name().to_string_lossy().starts_with("copy-"))
    );
    Ok(())
}

#[tokio::test]
async fn a_derived_day_changes_only_by_a_new_revision() -> R {
    let a = app().await?;
    let (status, saved) = import_daily(&a, DAILY_CSV).await?;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let changed = sqlx::query("update wearable_derived_day set value_numeric = 1 where source_row = 2")
        .execute(&a.rt.pool)
        .await;
    assert!(changed.is_err(), "an in-place value change was accepted");
    let superseded = sqlx::query(
        "update wearable_derived_day set status = 'superseded', superseded_at = now() where source_row = 2",
    )
    .execute(&a.rt.pool)
    .await?;
    assert_eq!(superseded.rows_affected(), 1);
    Ok(())
}

#[tokio::test]
async fn a_correction_committed_after_a_page_stays_out_of_its_continuation() -> R {
    use ownhealth_core::derived_wearables as dw;
    let a = app().await?;
    let (status, saved) = import_daily(&a, DAILY_CSV).await?;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let series: uuid::Uuid = saved["id"].as_str().unwrap_or_default().parse()?;
    let pid = a.family.profile("lucia");
    let date = |d| NaiveDate::from_ymd_opt(2026, 3, d).expect("synthetic date");
    let day: uuid::Uuid = sqlx::query_scalar("select id from wearable_derived_day where source_row = 2")
        .fetch_one(&a.rt.pool)
        .await?;
    let page = |cutoff| {
        let pool = a.rt.pool.clone();
        async move {
            let mut conn = pool.acquire().await?;
            let rows = dw::series(&mut conn, series, "hrv_rmssd", "median", date(29), date(29), cutoff).await?;
            Ok::<_, anyhow::Error>(rows.into_iter().map(|r| r.day.value).collect::<Vec<_>>())
        }
    };
    // The correction's transaction starts before the first page and commits after it.
    let mut correction = a.rt.pool.begin().await?;
    sqlx::query("select 1").execute(&mut *correction).await?;
    let cutoff: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(&a.rt.pool).await?;
    assert_eq!(page(Some(cutoff)).await?, vec![Some(38.5)]);
    let original = dw::target(&mut correction, pid, day).await?.expect("stored day");
    dw::correct(&mut correction, &original, Some(41.0), "Synthetic correction").await?;
    correction.commit().await?;
    assert_eq!(
        page(Some(cutoff)).await?,
        vec![Some(38.5)],
        "a continuation admitted a revision its first page did not see"
    );
    assert_eq!(page(None).await?, vec![Some(41.0)]);

    // A read while a correction is in progress waits for it, so it sees the committed revision.
    let mut second = a.rt.pool.begin().await?;
    let current: uuid::Uuid =
        sqlx::query_scalar("select id from wearable_derived_day where status = 'current' and source_row = 2")
            .fetch_one(&mut *second)
            .await?;
    let current = dw::target(&mut second, pid, current).await?.expect("current day");
    dw::correct(&mut second, &current, Some(42.0), "Synthetic second correction").await?;
    let waiting = tokio::spawn(page(None));
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!waiting.is_finished(), "a read went past a correction in progress");
    second.commit().await?;
    assert_eq!(waiting.await??, vec![Some(42.0)]);
    Ok(())
}

async fn post_json(a: &App, who: &str, uri: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user(who), None, None, "passkey").await?;
    let req = Request::post(uri)
        .header(header::COOKIE, format!("{COOKIE}={secret}"))
        .header(header::ORIGIN, a.rt.settings.base_url.as_str())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 26).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

#[tokio::test]
async fn a_daily_csv_original_does_not_move_to_another_profile() -> R {
    let a = app().await?;
    let (status, saved) = import_daily(&a, DAILY_CSV).await?;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let document: uuid::Uuid = sqlx::query_scalar("select document_id from wearable_derivation")
        .fetch_one(&a.rt.pool)
        .await?;
    let lucia = a.family.profile("lucia");
    let assign = |profile: &'static str| {
        let uri = format!("/documents/{document}/assign");
        let a = &a;
        async move { post_json(a, "sam", &uri, serde_json::json!({"profile": profile})).await }
    };
    let (status, refused) = assign("sam").await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a daily CSV moved away from its series: {refused}"
    );
    let owners: (Option<uuid::Uuid>, uuid::Uuid) = sqlx::query_as(
        "select d.profile_id, w.profile_id from wearable_derivation w join document d on d.id = w.document_id",
    )
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(
        owners,
        (Some(lucia), lucia),
        "the refusal changed the document or its series"
    );
    let jobs: i64 = sqlx::query_scalar("select count(*) from job where payload->>'document_id' = $1")
        .bind(document.to_string())
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(jobs, 0, "the refusal queued a re-import");
    // Confirming the profile it is on still works.
    let (status, kept) = assign("lucia").await?;
    assert_eq!(status, StatusCode::OK, "{kept}");
    let uri = format!(
        "/profiles/lucia/wearables/derived/{}?metric=hrv_rmssd&statistic=median&from=2026-03-29&to=2026-03-30",
        saved["id"].as_str().unwrap_or_default()
    );
    let (status, series) = get(&a, "sam", &uri).await?;
    assert_eq!(status, StatusCode::OK, "{series}");
    assert_eq!(series["items"][0]["value"], 38.5);
    Ok(())
}

async fn post_json(a: &App, who: &str, uri: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user(who), None, None, "passkey").await?;
    let req = Request::post(uri)
        .header(header::COOKIE, format!("{COOKIE}={secret}"))
        .header(header::ORIGIN, a.rt.settings.base_url.as_str())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 26).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

#[tokio::test]
async fn a_daily_csv_original_does_not_move_to_another_profile() -> R {
    let a = app().await?;
    let (status, saved) = import_daily(&a, DAILY_CSV).await?;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let document: uuid::Uuid = sqlx::query_scalar("select document_id from wearable_derivation")
        .fetch_one(&a.rt.pool)
        .await?;
    let lucia = a.family.profile("lucia");
    let assign = |profile: &'static str| {
        let uri = format!("/documents/{document}/assign");
        let a = &a;
        async move { post_json(a, "sam", &uri, serde_json::json!({"profile": profile})).await }
    };
    let (status, refused) = assign("sam").await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a daily CSV moved away from its series: {refused}"
    );
    let owners: (Option<uuid::Uuid>, uuid::Uuid) = sqlx::query_as(
        "select d.profile_id, w.profile_id from wearable_derivation w join document d on d.id = w.document_id",
    )
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(
        owners,
        (Some(lucia), lucia),
        "the refusal changed the document or its series"
    );
    let jobs: i64 = sqlx::query_scalar("select count(*) from job where payload->>'document_id' = $1")
        .bind(document.to_string())
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(jobs, 0, "the refusal queued a re-import");
    // Confirming the profile it is on still works.
    let (status, kept) = assign("lucia").await?;
    assert_eq!(status, StatusCode::OK, "{kept}");
    let uri = format!(
        "/profiles/lucia/wearables/derived/{}?metric=hrv_rmssd&statistic=median&from=2026-03-29&to=2026-03-30",
        saved["id"].as_str().unwrap_or_default()
    );
    let (status, series) = get(&a, "sam", &uri).await?;
    assert_eq!(status, StatusCode::OK, "{series}");
    assert_eq!(series["items"][0]["value"], 38.5);
    Ok(())
}

#[tokio::test]
async fn a_read_without_a_cutoff_returns_a_correction_committed_after_its_transaction_began() -> R {
    use ownhealth_core::derived_wearables as dw;
    let a = app().await?;
    let (status, saved) = import_daily(&a, DAILY_CSV).await?;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let series: uuid::Uuid = saved["id"].as_str().unwrap_or_default().parse()?;
    let pid = a.family.profile("lucia");
    let date = |d| NaiveDate::from_ymd_opt(2026, 3, d).expect("synthetic date");
    // The REST read's transaction starts, as a permission check starts it, before the correction.
    let mut read = a.rt.pool.begin().await?;
    sqlx::query("select now()").execute(&mut *read).await?;
    let mut correction = a.rt.pool.begin().await?;
    let day: uuid::Uuid = sqlx::query_scalar("select id from wearable_derived_day where source_row = 2")
        .fetch_one(&mut *correction)
        .await?;
    let original = dw::target(&mut correction, pid, day).await?.expect("stored day");
    dw::correct(&mut correction, &original, Some(41.0), "Synthetic correction").await?;
    correction.commit().await?;
    let rows = dw::series(&mut read, series, "hrv_rmssd", "median", date(29), date(29), None).await?;
    let seen: Vec<_> = rows.iter().map(|r| (r.day.value, r.status.as_str())).collect();
    assert_eq!(
        seen,
        vec![(Some(41.0), "current")],
        "a read without a cutoff returned a superseded value"
    );
    read.commit().await?;
    Ok(())
}
