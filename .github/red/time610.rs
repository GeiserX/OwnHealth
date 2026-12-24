//! Scratch only: what one call costs, before and after the change for #610, on the same data.
mod common;
use common::*;
use serde_json::json;
use std::time::Instant;

#[tokio::test]
async fn what_one_call_costs() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    for limit in ["rate_per_min", "egress_facts_per_day", "egress_bytes_per_day"] {
        w.set_limit(&tok, limit, 1_000_000_000).await?;
    }
    let pid = w.pid("alex");
    let mut c = w.conn().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "insert into wearable_source (profile_id, provider, device) values ('{pid}', 'apple_health', 'Apple Watch'); \
         insert into wearable_sample (profile_id, metric, t, v, tz_offset_min, source_id) \
         select '{pid}', m, now() - make_interval(hours => h), 50 + h % 20, 0, (select max(id) from wearable_source where profile_id = '{pid}') \
         from generate_series(1, 2160) h, unnest(array['steps', 'hr_resting', 'vo2max', 'hrv_rmssd']) m"
    )))
    .execute(&mut *c)
    .await?;
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut c, pid, None, None).await?;
    sqlx::raw_sql("analyze").execute(&mut *c).await?;
    drop(c);
    let cl = w.connect_real(&tok).await?;
    let to = today();
    let from = to - chrono::Duration::days(60);
    let calls = [
        ("list_profiles", json!({})),
        ("get_health_status", json!({"profile": "alex"})),
        ("search_observations", json!({"profile": "alex", "loinc": "13457-7"})),
        ("get_trend", json!({"profile": "alex", "code": "steps", "window": "P30D"})),
        ("get_wearables", json!({"profile": "alex", "view": "series", "metric": "steps", "from": from.to_string(), "to": to.to_string()})),
    ];
    let mut times = vec![Vec::new(); calls.len()];
    for round in 0..160 {
        for (i, (tool, args)) in calls.iter().enumerate() {
            let t = Instant::now();
            cl.call_tool(tool, args.clone()).await?.ok();
            if round >= 10 {
                times[i].push(t.elapsed().as_secs_f64() * 1000.0);
            }
        }
    }
    for (i, (tool, _)) in calls.iter().enumerate() {
        times[i].sort_by(f64::total_cmp);
        let t = &times[i];
        println!("TIME {tool} median {:.2} ms p90 {:.2} ms", t[t.len() / 2], t[t.len() * 9 / 10]);
    }
    Ok(())
}
