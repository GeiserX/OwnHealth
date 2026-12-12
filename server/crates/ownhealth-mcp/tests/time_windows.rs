//! One time window for every observation read: a result belongs to its local clinical day, a window
//! counts both its ends, and an answer pinned to an as_of never shows what came after it.

mod common;

use common::*;
use ownhealth_core::observations::{CommitOptions, EffectivePrecision, commit_observation};
use ownhealth_core::provenance::SrcRef;
use serde_json::{Value, json};

fn col(v: &Value, key: &str) -> Vec<Value> {
    v.as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|x| x[key].clone())
        .collect()
}

/// A synthetic exact-time reading of the made-up analyte `tw_marker`, taken at `at` (with its offset).
async fn exact(w: &World, value: &str, at: &str) -> anyhow::Result<String> {
    let pid = w.pid("alex");
    let mut c = w.conn().await?;
    let m = obs(
        "Synthetic window marker",
        value,
        Some("mg/dL"),
        "tw_marker",
        None,
        "2026-01-01",
    )
    .printed("effective_at", json!(at))
    .model(pid)?;
    let opts = CommitOptions {
        effective_precision: EffectivePrecision::Exact,
        ..CommitOptions::new("person")
    };
    Ok(commit_observation(&mut c, &m, &SrcRef::New(manual(pid)), opts)
        .await?
        .src_id)
}

/// Synthetic rows are written now; an answer pinned to an earlier as_of reads only rows recorded by
/// then, so the test rows (groups `tw_*`) are dated as recorded long before.
async fn backdate(w: &World) -> R {
    w.exec(
        "alter table observation disable trigger user;
         update observation set recorded_at = '2001-01-01T00:00:00Z' where alias_group like 'tw\\_%';
         alter table observation enable trigger user;",
    )
    .await?;
    Ok(())
}

async fn rollup_days(w: &World, metric: &str, days: &[(&str, f32, f32)]) -> R {
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', 'Synthetic Watch') \
         returning id",
    )
    .bind(pid)
    .fetch_one(&w.db.pool)
    .await?;
    for (day, v, coverage) in days {
        sqlx::query(
            "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
             v_p10, v_p50, v_p90, coverage) values ($1, $2, $3, 'day', $4, 1, $5, $5, $5, $5, $5, $5, $5, $6)",
        )
        .bind(pid)
        .bind(metric)
        .bind(sid)
        .bind(format!("{day}T00:00:00Z").parse::<chrono::DateTime<chrono::Utc>>()?)
        .bind(v)
        .bind(coverage)
        .execute(&w.db.pool)
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_reading_after_local_midnight_is_found_and_shown_on_its_own_day() -> R {
    let w = world().await?;
    // 00:30 on 2 May in UTC+2 is 22:30 on 1 May in UTC; 23:30 on 3 May in UTC-5 is 04:30 on 4 May in UTC
    let east = exact(&w, "101", "2026-05-02T00:30:00+02:00").await?;
    let west = exact(&w, "103", "2026-05-03T23:30:00-05:00").await?;
    backdate(&w).await?;
    let c = w.connect(&w.tok().await?).await?;
    let search = |from: &str, to: &str| json!({"profile": "alex", "query": "Synthetic window marker", "detail": "full", "from": from, "to": to});

    let may2 = c
        .call("search_observations", search("2026-05-02", "2026-05-02"))
        .await?
        .ok();
    assert_eq!(col(&may2["data"]["results"], "src"), vec![json!(east)], "{may2}");
    assert_eq!(col(&may2["data"]["results"], "date"), vec![json!("2026-05-02")]);
    let may1 = c
        .call("search_observations", search("2026-05-01", "2026-05-01"))
        .await?
        .ok();
    assert_eq!(may1["data"]["results"], json!([]), "{may1}");

    let may3 = c
        .call("search_observations", search("2026-05-03", "2026-05-03"))
        .await?
        .ok();
    assert_eq!(col(&may3["data"]["results"], "src"), vec![json!(west)], "{may3}");
    assert_eq!(col(&may3["data"]["results"], "date"), vec![json!("2026-05-03")]);
    let may4 = c
        .call("search_observations", search("2026-05-04", "2026-05-04"))
        .await?
        .ok();
    assert_eq!(may4["data"]["results"], json!([]), "{may4}");

    // an unrestricted search, the raw trend and the daily trend all print the local day
    let all = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Synthetic window marker", "detail": "full"}),
        )
        .await?
        .ok();
    let mut dates = col(&all["data"]["results"], "date");
    dates.sort_by_key(ToString::to_string);
    assert_eq!(dates, vec![json!("2026-05-02"), json!("2026-05-03")]);
    // This synthetic marker has no conversion table. Aggregate its reported unit.
    let c = w
        .connect(
            &w.token(Tok {
                units: "as_reported",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    for resolution in ["raw", "day"] {
        let trend = c
            .call(
                "get_trend",
                json!({"profile": "alex", "code": "Synthetic window marker", "window": "all",
                       "resolution": resolution, "as_of": "2026-06-01"}),
            )
            .await?
            .ok();
        assert_eq!(
            col(&trend["data"]["points"], "date"),
            vec![json!("2026-05-02"), json!("2026-05-03")],
            "{resolution}: {trend}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_trend_window_starts_on_the_calendar_day_and_reads_local_days() -> R {
    let w = world().await?;
    // P1M back from 2 June is 2 May: the reading taken at 00:30 on 2 May (UTC+2) is inside
    exact(&w, "101", "2026-05-02T00:30:00+02:00").await?;
    // and one taken at 23:30 on 1 May (UTC+2), still 1 May in UTC too, is outside
    exact(&w, "99", "2026-05-01T23:30:00+02:00").await?;
    backdate(&w).await?;
    let c = w.connect(&w.tok().await?).await?;
    let trend = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Synthetic window marker", "window": "P1M", "as_of": "2026-06-02"}),
        )
        .await?
        .ok();
    assert_eq!(
        col(&trend["data"]["points"], "date"),
        vec![json!("2026-05-02")],
        "{trend}"
    );
    Ok(())
}

#[tokio::test]
async fn a_three_year_window_from_the_31st_keeps_its_day() -> R {
    let w = world().await?;
    // P3Y back from 31 March 2026 is 31 March 2023: 29 March 2023 is outside, 31 March inside
    exact(&w, "90", "2023-03-29T10:00:00+00:00").await?;
    let inside = exact(&w, "95", "2023-03-31T10:00:00+00:00").await?;
    backdate(&w).await?;
    let c = w.connect(&w.tok().await?).await?;
    let trend = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Synthetic window marker", "window": "P3Y", "as_of": "2026-03-31"}),
        )
        .await?
        .ok();
    assert_eq!(col(&trend["data"]["points"], "src"), vec![json!(inside)], "{trend}");
    Ok(())
}

#[tokio::test]
async fn trend_coverage_counts_both_ends_of_the_window() -> R {
    let w = world().await?;
    // yesterday has data, today has none: one day out of two
    rollup_days(&w, "hr_resting", &[("2026-11-06", 55.0, 1.0)]).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let all = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "hr_resting", "window": "all", "as_of": "2026-11-07"}),
        )
        .await?
        .ok();
    assert_eq!(all["data"]["coverage_pct"], json!(50), "{all}");
    // P7D back from 7 Nov starts on 31 Oct: eight days with both ends counted, one with data (12.5%)
    let week = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "hr_resting", "window": "P7D", "as_of": "2026-11-07"}),
        )
        .await?
        .ok();
    assert_eq!(week["data"]["coverage_pct"], json!(12), "{week}");
    Ok(())
}

#[tokio::test]
async fn wearable_coverage_names_its_scale_in_both_views() -> R {
    let w = world().await?;
    rollup_days(&w, "hr_resting", &[("2026-11-06", 55.0, 0.5)]).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let window = |view: &str| json!({"profile": "alex", "view": view, "metric": "hr_resting", "from": "2026-11-06", "to": "2026-11-06"});
    let series = c.call("get_wearables", window("series")).await?.ok();
    let summary = c.call("get_wearables", window("summary")).await?.ok();
    let day = &series["data"]["items"][0];
    let all = &summary["data"]["items"][0];
    // the same half-covered day: a fraction per day, a percent over the window, each named so
    assert_eq!(day["coverage"], json!(0.5), "{series}");
    assert!(day.get("coverage_pct").is_none(), "{series}");
    assert_eq!(all["coverage_pct"], json!(50.0), "{summary}");
    assert!(all.get("coverage").is_none(), "{summary}");
    Ok(())
}

#[tokio::test]
async fn a_search_pinned_to_an_as_of_never_shows_a_later_day() -> R {
    let w = world().await?;
    rollup_days(
        &w,
        "hr_resting",
        &[
            ("2026-11-01", 55.0, 1.0),
            ("2026-11-04", 56.0, 1.0),
            ("2026-11-07", 57.0, 1.0),
        ],
    )
    .await?;
    exact(&w, "101", "2026-11-06T10:00:00+00:00").await?;
    backdate(&w).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let rollups = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "hr_resting", "category": "wearable", "detail": "full",
                   "as_of": "2026-11-04", "to": "2026-11-07"}),
        )
        .await?
        .ok();
    assert_eq!(
        col(&rollups["data"]["results"], "date"),
        vec![json!("2026-11-04"), json!("2026-11-01")],
        "{rollups}"
    );
    // a rollup keeps no history: the answer says what as_of cannot rebuild
    assert!(
        rollups["limitations"].as_array().into_iter().flatten().any(|l| l
            .as_str()
            .is_some_and(|l| l.starts_with("Wearable days are read as stored now"))),
        "{rollups}"
    );
    let labs = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Synthetic window marker", "as_of": "2026-11-05", "to": "2026-11-07"}),
        )
        .await?
        .ok();
    assert_eq!(labs["data"]["results"], json!([]), "{labs}");
    Ok(())
}

#[tokio::test]
async fn genome_findings_pinned_to_a_time_leave_out_a_later_import_that_day() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut c = w.conn().await?;
    // the store's clock: the query is pinned two seconds before this import
    let before: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now() - interval '2 seconds'")
        .fetch_one(&mut *c)
        .await?;
    let ds = add_dataset(&mut c, pid).await?;
    add_finding(&mut c, pid, ds, &fact_hex(), "pgx", Some("TWGENE1"), Finding::default()).await?;
    drop(c);
    let client = w.connect_real(&w.tok().await?).await?;
    let ask = |as_of: String| json!({"profile": "alex", "gene": "TWGENE1", "min_evidence": "E1", "as_of": as_of});
    let pinned = client
        .call(
            "get_genome_findings",
            ask(before.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
        )
        .await?
        .ok();
    assert!(
        col(&pinned["data"]["findings"], "gene").is_empty(),
        "a dataset imported after the pinned time is not on file yet: {pinned}"
    );
    let now = client
        .call(
            "get_genome_findings",
            json!({"profile": "alex", "gene": "TWGENE1", "min_evidence": "E1"}),
        )
        .await?
        .ok();
    assert_eq!(col(&now["data"]["findings"], "gene"), vec![json!("TWGENE1")], "{now}");
    Ok(())
}

#[tokio::test]
async fn a_status_read_by_day_says_the_time_in_as_of_is_not_applied() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call(
            "get_health_status",
            json!({"profile": "alex", "as_of": "2026-11-04T09:00:00Z"}),
        )
        .await?
        .ok();
    assert!(
        env["limitations"].as_array().into_iter().flatten().any(|l| l
            .as_str()
            .is_some_and(|l| l.starts_with("This answer is read for the whole as_of day"))),
        "{env}"
    );
    let day = c
        .call("get_health_status", json!({"profile": "alex", "as_of": "2026-11-04"}))
        .await?
        .ok();
    assert!(
        !day["limitations"].as_array().into_iter().flatten().any(|l| l
            .as_str()
            .is_some_and(|l| l.starts_with("This answer is read for the whole as_of day"))),
        "{day}"
    );
    Ok(())
}
