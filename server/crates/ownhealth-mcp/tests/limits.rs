//! `tests/mcp/test_mcp_limits.py`: per-token rate limit, daily egress budget, usage counters and the
//! audit log (no payloads). `test_usage_route` lives in `ownhealth-api/tests/mcp_usage.rs`.

mod common;

use chrono::{Duration, TimeZone, Utc};
use common::*;
use ownhealth_mcp::limits::take_call;
use serde_json::{Value, json};

#[tokio::test]
async fn rate_limit_per_token() -> R {
    let w = world().await?;
    let (slow, other) = (w.tok().await?, w.tok().await?);
    w.set_limit(&slow, "rate_per_min", 2).await?;
    let c = w.connect(&slow).await?;
    for _ in 0..2 {
        c.call_tool("get_health_status", json!({"profile": "alex"})).await?.ok();
    }
    let e = c
        .call_tool("get_health_status", json!({"profile": "alex"}))
        .await?
        .err();
    assert_eq!(e["code"], "rate_limited");
    assert!(e["retry_after_s"].as_f64().unwrap_or(0.0) > 0.0);
    w.connect(&other)
        .await?
        .call_tool("get_health_status", json!({"profile": "alex"}))
        .await?
        .ok();
    Ok(())
}

#[tokio::test]
async fn bucket_refills() -> R {
    let w = world().await?;
    let tid = w.token_id(&w.tok().await?).await?;
    let t0 = Utc.with_ymd_and_hms(2026, 11, 7, 12, 0, 0).single();
    let mut tx = w.db.pool.begin().await?;
    let mut results = Vec::new();
    for _ in 0..21 {
        results.push(take_call(&mut tx, tid, 60, t0).await?);
    }
    assert!(results[..20].iter().all(Option::is_none));
    assert!(results[20].is_some());
    let t1 = t0.map(|t| t + Duration::seconds(1));
    assert!(take_call(&mut tx, tid, 60, t1).await?.is_none());
    assert!(take_call(&mut tx, tid, 60, t1).await?.is_some());
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn daily_egress_budget() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    w.set_limit(&tok, "egress_facts_per_day", 10).await?;
    let c = w.connect(&tok).await?;
    let args = json!({"profile": "alex", "loinc": "13457-7", "detail": "full"});
    let first = c.call_tool("search_observations", args.clone()).await?.ok();
    assert_eq!(first["data"]["results"].as_array().map(Vec::len), Some(8));
    let e = c.call_tool("search_observations", args).await?.err();
    assert_eq!(e["code"], "egress_budget_exhausted");
    assert_eq!(e["facts_today"], 8);
    // the remedy names only what exists: the reset day, and asking for less
    let fix = e["fix"].as_str().unwrap_or_default();
    assert!(!fix.contains("Settings") && fix.contains("resets_on"), "{fix}");
    assert!(e["resets_on"].as_str().is_some_and(|d| d.len() == 10), "{e}");
    let (calls, facts): (i32, i32) = sqlx::query_as("select calls, facts from mcp_usage where token_id = $1")
        .bind(w.token_id(&tok).await?)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!((calls, facts), (2, 8));
    Ok(())
}

#[tokio::test]
async fn every_call_is_audited_without_payloads() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    let secret_query = "colesterol de mi padre";
    let c = w.connect(&tok).await?;
    c.call_tool(
        "search_observations",
        json!({"profile": "alex", "query": "Colesterol LDL"}),
    )
    .await?
    .ok();
    c.call_tool("search_observations", json!({"profile": "alex", "query": secret_query}))
        .await?;
    c.call_tool("get_health_status", json!({"profile": "carmen"})).await?;
    c.call_tool("get_trend", json!({"profile": "alex", "code": "13457-7"}))
        .await?;
    let rows: Vec<(Value,)> = sqlx::query_as("select to_jsonb(a) from audit_event a where token_id = $1 order by id")
        .bind(w.token_id(&tok).await?)
        .fetch_all(&w.db.pool)
        .await?;
    let rows: Vec<Value> = rows.into_iter().map(|r| r.0).collect();
    let tools: Vec<&str> = rows.iter().map(|r| r["tool"].as_str().unwrap_or_default()).collect();
    assert_eq!(
        tools,
        [
            "search_observations",
            "search_observations",
            "get_health_status",
            "get_trend"
        ]
    );
    for r in &rows {
        assert_eq!(r["via"], "mcp");
        assert_eq!(r["actor_kind"], "token");
        assert!(
            r["action"].as_str().unwrap_or_default().starts_with("tools/call:"),
            "{r}"
        );
    }
    let kinds: Vec<&str> = rows
        .iter()
        .map(|r| r["result_kind"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(kinds, ["ok", "ok", "denied", "ok"]);
    assert_eq!(rows[0]["src_ids"], json!([w.s("ldl_latest")]));
    assert_eq!(rows[0]["rows_out"], 1);
    assert!(rows[0]["bytes_out"].as_i64().unwrap_or(0) > 0);
    assert_eq!(rows[0]["profile_id"], json!(w.pid("alex")));
    assert_eq!(rows[0]["client"], "Claude Code · test");
    assert!(
        rows[3]["args_summary"]
            .as_str()
            .unwrap_or_default()
            .contains("code=13457-7")
    );
    let everything = dumps(&json!(rows));
    assert!(!everything.contains(secret_query) && !everything.contains("Colesterol"));
    let summaries = dumps(&json!(
        rows.iter().map(|r| r["args_summary"].clone()).collect::<Vec<_>>()
    ));
    assert!(!summaries.contains("97"));
    assert!(
        rows[1]["args_summary"]
            .as_str()
            .unwrap_or_default()
            .contains("query=h:")
    );
    Ok(())
}

#[tokio::test]
async fn propose_daily_cap() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    w.set_limit(&tok, "proposals_per_day", 1).await?;
    let c = w.connect(&tok).await?;
    let note = |t: &str| json!({"profile": "alex", "kind": "note", "payload": {"text": t}});
    c.call_tool("propose", note("first")).await?.ok();
    let again = c.call_tool("propose", note("first")).await?.ok();
    assert_eq!(again["data"]["duplicate_of_open_proposal"], true);
    let e = c.call_tool("propose", note("second")).await?.err();
    assert_eq!(e["code"], "propose_cap");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_first_calls_on_new_token_respect_rate_limit() -> R {
    let w = world().await?;
    let tid = w.token_id(&w.tok().await?).await?;
    let t0 = Utc.with_ymd_and_hms(2026, 11, 7, 12, 0, 0).single();

    // tx1 takes the single allowed call (rate_per_min = 1) and holds its transaction open.
    let mut tx1 = w.db.pool.begin().await?;
    assert!(
        take_call(&mut tx1, tid, 1, t0).await?.is_none(),
        "first call on a new token must be allowed"
    );

    // tx2 starts concurrently against the same brand-new token and must block on tx1's lock.
    let pool = w.db.pool.clone();
    let tx2_handle = tokio::spawn(async move {
        let mut tx2 = pool.begin().await?;
        let wait = take_call(&mut tx2, tid, 1, t0).await?;
        tx2.commit().await?;
        Ok::<Option<f64>, anyhow::Error>(wait)
    });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "select exists (
                select 1 from pg_stat_activity
                where datname = current_database()
                  and pid != pg_backend_pid()
                  and wait_event_type = 'Lock'
                  and query like '%mcp_rate%'
            )",
        )
        .fetch_one(&w.db.pool)
        .await?;
        if waiting {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for tx2 to block on mcp_rate lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    tx1.commit().await?;
    let tx2_wait = tx2_handle.await??;
    assert!(
        tx2_wait.is_some_and(|wait| wait > 0.0),
        "concurrent second first-call must be rate-limited, got {tx2_wait:?}"
    );
    let left: f64 = sqlx::query_scalar("select tokens from mcp_rate where token_id = $1")
        .bind(tid)
        .fetch_one(&w.db.pool)
        .await?;
    assert!(left.abs() < 1e-9, "bucket should be drained to 0, got {left}");
    Ok(())
}
