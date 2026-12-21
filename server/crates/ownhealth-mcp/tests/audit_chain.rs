//! The audit hash chain (migrations/1250_audit_chain.sql) on the MCP path: every get_health_status
//! call links its audit row at commit, and the status still answers in under 300 ms at p95 while
//! another writer keeps adding audit rows. The latency budget measures wall time, so it is ignored in
//! the parallel suite and runs alone (`-- --ignored`); the chain checks run in the default suite.
//! Synthetic data only.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use common::*;
use ownhealth_core::audit::{AuditEvent, verify_chain, write_audit};
use serde_json::json;

/// Calls for the chain check in the default suite.
const CHAIN_RUNS: usize = 20;
/// Untimed calls before the latency budget starts timing (connection pool, caches, query plans).
const WARMUP: usize = 5;
/// Timed calls for the latency budget. With 100 calls the p95 is the 95th-fastest call, so it fails
/// only when 6 or more calls are slow: one or two runner hiccups cannot fail it, a real regression does.
const TIMED_RUNS: usize = 100;
const BUDGET_MS: f64 = 300.0;

/// Makes `warmup` untimed then `runs` timed get_health_status calls while a second writer keeps adding
/// audit rows, checks that every call linked its audit row and that the chain still verifies, and
/// returns the timed call times in ms.
async fn status_calls_with_a_second_writer(warmup: usize, runs: usize) -> anyhow::Result<Vec<f64>> {
    let w = world().await?;
    let tok = w.tok().await?;
    // the calls must not hit the token's per-minute or daily caps: this measures latency, not limits
    for limit in ["rate_per_min", "egress_facts_per_day", "egress_bytes_per_day"] {
        w.set_limit(&tok, limit, 1_000_000_000).await?;
    }
    let c = Client::connect(w.real_app(), Some(&tok), "auto").await?;
    // a second writer contends for the chain head the whole time
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (pool, stop) = (w.db.pool.clone(), stop.clone());
        tokio::spawn(async move {
            let mut n = 0_u32;
            while !stop.load(Ordering::Relaxed) {
                let mut tx = pool.begin().await?;
                write_audit(&mut tx, &AuditEvent::new("system", "job", "read")).await?;
                tx.commit().await?;
                n += 1;
            }
            anyhow::Ok(n)
        })
    };
    for _ in 0..warmup {
        let env = c.call_tool("get_health_status", json!({"profile": "alex"})).await?.ok();
        assert_envelope(&env);
    }
    let mut times = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = Instant::now();
        let env = c.call_tool("get_health_status", json!({"profile": "alex"})).await?.ok();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_envelope(&env);
    }
    stop.store(true, Ordering::Relaxed);
    let background = writer.await??;
    assert!(background > 0, "the second writer added no audit rows");
    let linked: i64 = sqlx::query_scalar(
        "select count(*) from audit_chain c join audit_event e on e.id = c.event_id where e.tool = 'get_health_status'",
    )
    .fetch_one(&w.db.pool)
    .await?;
    assert_eq!(usize::try_from(linked)?, warmup + runs);
    let check = verify_chain(&mut *w.db.pool.acquire().await?).await?;
    assert!(check.ok(), "{check:?}");
    eprintln!(
        "{} get_health_status calls, {background} other audit rows",
        warmup + runs
    );
    Ok(times)
}

#[tokio::test]
async fn every_get_health_status_call_links_into_the_chain() -> R {
    status_calls_with_a_second_writer(0, CHAIN_RUNS).await?;
    Ok(())
}

// two workers: on one thread the second writer and the timed calls take turns, so the budget
// measured the test's own scheduling instead of the server
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "latency budget: runs alone in CI"]
async fn get_health_status_is_under_300ms_p95_with_the_chain() -> R {
    let mut times = status_calls_with_a_second_writer(WARMUP, TIMED_RUNS).await?;
    times.sort_by(f64::total_cmp);
    // nearest-rank p95: the 95th of 100 sorted calls
    let p95 = times[TIMED_RUNS * 95 / 100 - 1];
    let summary = format!(
        "get_health_status p95 {p95:.1} ms, median {:.1} ms, max {:.1} ms over {TIMED_RUNS} timed runs \
         after {WARMUP} warm-up calls (budget {BUDGET_MS} ms)",
        times[TIMED_RUNS / 2],
        times[TIMED_RUNS - 1]
    );
    eprintln!("{summary}");
    assert!(p95 < BUDGET_MS, "{summary}");
    Ok(())
}
