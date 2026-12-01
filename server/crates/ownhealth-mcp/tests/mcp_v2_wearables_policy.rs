//! get_wearables under the provider policy (`data/connectors/providers.yaml`): a withheld vendor's
//! days are counted in `withheld.vendor_terms` and said in `limitations`, never shown or named. The
//! golden pins the envelope's shape; the contract suite cannot seed a withheld provider over HTTP.

mod common;

use chrono::{Duration, NaiveDate, Utc};
use common::*;
use ownhealth_contract_tests::shape::assert_shape;
use serde_json::{Value, json};

const VENDOR_TERMS: &str = ownhealth_ingest_structured::wearables::VENDOR_TERMS_SENTENCE;

fn today() -> NaiveDate {
    Utc::now().date_naive()
}

/// One wearable_source of Alex's with daily `metric` rollups `ago` days before today.
async fn days(w: &World, provider: &str, device: &str, metric: &str, ago: &[i64], v: f32) -> anyhow::Result<()> {
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "with s as (insert into wearable_source (profile_id, provider, device) values ($1, $2, $3) \
         on conflict do nothing returning id) select id from s union all \
         select id from wearable_source where profile_id = $1 and provider = $2 and device = $3 limit 1",
    )
    .bind(pid)
    .bind(provider)
    .bind(device)
    .fetch_one(&w.db.pool)
    .await?;
    for d in ago {
        let t = (today() - Duration::days(*d)).and_hms_opt(0, 0, 0).map(|t| t.and_utc());
        sqlx::query(
            "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
             v_p10, v_p50, v_p90, coverage) values ($1, $2, $3, 'day', $4, 1, $5, $5, $5, $5, $5, $5, $5, 1)",
        )
        .bind(pid)
        .bind(metric)
        .bind(sid)
        .bind(t)
        .bind(v)
        .execute(&w.db.pool)
        .await?;
    }
    Ok(())
}

fn says_vendor_terms(env: &Value) -> bool {
    env["limitations"]
        .as_array()
        .is_some_and(|l| l.iter().any(|x| x.as_str() == Some(VENDOR_TERMS)))
}

#[tokio::test]
async fn get_wearables_counts_a_withheld_vendors_days_and_never_names_it() -> R {
    let w = world().await?;
    // the Apple Watch is served: resting heart rate 5 to 9 days ago
    days(&w, "apple_health", "Apple Watch", "hr_resting", &[5, 6, 7, 8, 9], 55.0).await?;
    // the Oura ring is withheld: newer days, more of them, and a metric the watch lacks
    let recent: Vec<i64> = (0..20).collect();
    days(&w, "oura", "Oura Ring", "hr_resting", &recent, 48.0).await?;
    days(&w, "oura", "Oura Ring", "hrv_rmssd", &recent, 61.0).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let window = json!({
        "profile": "alex",
        "from": (today() - Duration::days(30)).to_string(),
        "to": today().to_string(),
    });

    // the summary shows only the watch's metric and day; the ring's 40 days are counted
    let res = c.call("get_wearables", window.clone()).await?;
    let summary = res.ok();
    assert_eq!(summary["withheld"]["vendor_terms"], 40, "{summary}");
    assert!(says_vendor_terms(&summary), "{summary}");
    assert!(res.text.contains("vendor_terms=40"), "{}", res.text);
    let items = summary["data"]["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), 1, "{summary}");
    assert_eq!(items[0]["metric"], "hr_resting");
    assert_eq!(items[0]["value"], json!(55.0));
    assert!(!dumps(&summary).contains("Oura"), "{summary}");

    // the series shows the watch's five days; the ring's twenty are counted
    let series = c
        .call(
            "get_wearables",
            json!({"profile": "alex", "view": "series", "metric": "hr_resting",
                   "from": window["from"], "to": window["to"]}),
        )
        .await?
        .ok();
    assert_eq!(series["withheld"]["vendor_terms"], 20, "{series}");
    assert!(says_vendor_terms(&series), "{series}");
    let points = series["data"]["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(points.len(), 5, "{series}");
    assert!(points.iter().all(|p| p["value"] == json!(55.0)), "{series}");
    assert!(!dumps(&series).contains("Oura"), "{series}");

    // a metric only the withheld vendor holds: nothing shown, and the count says why
    let only = c
        .call(
            "get_wearables",
            json!({"profile": "alex", "view": "series", "metric": "hrv_rmssd",
                   "from": window["from"], "to": window["to"]}),
        )
        .await?
        .ok();
    assert_eq!(only["data"]["items"], json!([]), "{only}");
    assert_eq!(only["withheld"]["vendor_terms"], 20, "{only}");
    assert!(says_vendor_terms(&only), "{only}");
    assert!(!dumps(&only).contains("Oura"), "{only}");
    Ok(())
}

#[tokio::test]
async fn get_wearables_vendor_terms_envelope_matches_its_golden() -> R {
    let w = world().await?;
    days(&w, "apple_health", "Apple Watch", "hr_resting", &[5, 6, 7, 8, 9], 55.0).await?;
    let recent: Vec<i64> = (0..20).collect();
    days(&w, "oura", "Oura Ring", "hr_resting", &recent, 48.0).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let series = c
        .call(
            "get_wearables",
            json!({
                "profile": "alex",
                "view": "series",
                "metric": "hr_resting",
                "from": (today() - Duration::days(30)).to_string(),
                "to": today().to_string(),
            }),
        )
        .await?
        .ok();
    assert_eq!(series["withheld"]["vendor_terms"], 20, "{series}");
    assert_shape("mcp_v2_wearables_vendor_terms", &series)?;
    Ok(())
}
