//! Job `state.rebuild` (0.1.1 tests/state/test_job.py): rebuilds and stores the state; a second
//! run with the same data writes nothing.

mod common;

use std::sync::Arc;

use common::seeded;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::jobs::{Job, JobContext, handler_for};
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde_json::{Value, json};
use uuid::Uuid;

async fn count(pool: &sqlx::PgPool, pid: Uuid) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("select count(*) from state_snapshot where profile_id = $1")
            .bind(pid)
            .fetch_one(pool)
            .await?,
    )
}

fn job(payload: Value) -> Job {
    Job {
        id: 0,
        queue: "core".into(),
        kind: "state.rebuild".into(),
        payload,
        attempts: 0,
        max_attempts: 3,
        dedupe_key: None,
    }
}

#[tokio::test]
async fn state_rebuild_job() -> anyhow::Result<()> {
    let s = seeded().await?;
    ownhealth_rules::register();
    let handler = handler_for("state.rebuild").ok_or_else(|| anyhow::anyhow!("no handler"))?;
    let dir = std::env::temp_dir().join(format!("oh-rules-job-{}", ownhealth_core::ids::token_hex(4)));
    let ctx = JobContext::new(
        s.pool().clone(),
        Arc::new(s.db.settings(&dir)?),
        BlobStore::new(dir.join("blobs"))?,
    );
    let pid = s.pid("lucia");
    let one = job(json!({"profile_id": pid.to_string(), "as_of": "2026-06-30"}));
    let before = count(s.pool(), pid).await?;
    let out = handler(ctx.clone(), one.clone()).await?.unwrap_or_default();
    let hash = out["hashes"][pid.to_string()].clone();
    assert!(
        out["profiles"] == 1 && hash.as_str().is_some_and(|h| h.starts_with("sha256:")),
        "{out}"
    );
    assert_eq!(count(s.pool(), pid).await?, before + 1);
    assert_eq!(handler(ctx.clone(), one).await?.unwrap_or_default(), out); // idempotent: same hash
    assert_eq!(count(s.pool(), pid).await?, before + 1);
    let every = handler(ctx.clone(), job(json!({"as_of": "2026-06-30"})))
        .await?
        .unwrap_or_default();
    assert_eq!(every["hashes"][pid.to_string()], hash);
    assert!(every["profiles"].as_i64().is_some_and(|n| n >= 4), "{every}");
    let bad = handler(ctx, job(json!({"as_of": "30/06/2026"}))).await;
    assert!(bad.is_err_and(|e| e.type_name == "PermanentJobError"));
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// The guard a rebuild stores with (#375): read from one REPEATABLE READ snapshot, its state is
/// refused (40001) when another writer stored the day's state after that snapshot began, so a
/// rebuild that read before a correction never overwrites the state a later reader stored. The job
/// then runs again and reads the correction.
#[tokio::test]
async fn a_rebuild_that_read_old_rows_never_overwrites_a_newer_state() -> anyhow::Result<()> {
    let s = seeded().await?;
    let pid = s.pid("lucia");
    let as_of = chrono::NaiveDate::from_ymd_opt(2026, 6, 30).ok_or_else(|| anyhow::anyhow!("date"))?;
    let mut first = s.pool().acquire().await?;
    ownhealth_rules::build_state(&mut first, pid, as_of, None).await?;
    drop(first);

    let mut stale = s.pool().begin_with("begin isolation level repeatable read").await?;
    let (body, _) = ownhealth_rules::evaluate_state(&mut stale, pid, as_of, None).await?;
    // a later reader stores a newer state for the same day
    sqlx::query("update state_snapshot set state_hash = '\\x00'::bytea, body = body || '{\"newer\": true}' where profile_id = $1")
        .bind(pid)
        .execute(s.pool())
        .await?;
    let pack = ownhealth_rules::load_pack()?;
    let refused = ownhealth_rules::store_snapshot(&mut stale, pid, &body, &pack).await;
    let code = match &refused {
        Err(ownhealth_core::Error::Db(e)) => e.as_database_error().and_then(|d| d.code()).map(|c| c.to_string()),
        _ => None,
    };
    assert_eq!(code.as_deref(), Some("40001"), "{refused:?}");
    stale.rollback().await?;
    let newer: bool = sqlx::query_scalar("select bool_and(body ? 'newer') from state_snapshot where profile_id = $1")
        .bind(pid)
        .fetch_one(s.pool())
        .await?;
    assert!(newer, "the stale read overwrote the newer state");
    Ok(())
}

/// #469: the follow-up rebuild of a change can find the day's state already stored by another
/// rebuild, and then writes nothing. A rebuild that read before the change still cannot store its
/// older state after that: the day's row changed after its snapshot began, so Postgres refuses the
/// write (40001), the job runs again, and the newer state stays.
#[tokio::test]
async fn a_rebuild_that_read_before_a_change_never_outlasts_an_unchanged_follow_up() -> anyhow::Result<()> {
    let s = seeded().await?;
    ownhealth_rules::register();
    let handler = handler_for("state.rebuild").ok_or_else(|| anyhow::anyhow!("no handler"))?;
    let dir = std::env::temp_dir().join(format!("oh-rules-race-{}", ownhealth_core::ids::token_hex(4)));
    let ctx = JobContext::new(
        s.pool().clone(),
        Arc::new(s.db.settings(&dir)?),
        BlobStore::new(dir.join("blobs"))?,
    );
    let pid = s.pid("lucia");
    let key = pid.to_string();
    let one = job(json!({"profile_id": key.clone(), "as_of": "2026-06-30"}));
    let as_of = chrono::NaiveDate::from_ymd_opt(2026, 6, 30).ok_or_else(|| anyhow::anyhow!("date"))?;
    let hash_of = |out: Option<Value>| out.unwrap_or_default()["hashes"][&key].clone();
    let before = hash_of(handler(ctx.clone(), one.clone()).await?);

    // a rebuild reads the profile before the change, the way the job does, and keeps that read open
    let mut stale = ownhealth_rules::begin_profile_read(s.pool()).await?;
    let (old, _) = ownhealth_rules::evaluate_state(&mut stale, pid, as_of, None).await?;
    assert_eq!(old["state_hash"], before);

    // the change commits; one rebuild stores the new state, and its follow-up finds it unchanged
    let mut c = s.pool().acquire().await?;
    let obs = ObservationIn::from_json(json!({
        "profile_id": pid, "printed_name": "LDL", "printed_value": "190", "printed_unit": "mg/dL",
        "value_num": "190", "alias_group": "ldl", "loinc": "13457-7", "unit_ucum": "mg/dL",
        "derivation_version": "test", "effective_at": "2026-06-15T08:00:00+02:00",
    }))?;
    let src = SrcIn {
        profile_id: Some(pid),
        label: Some("LabNorte".into()),
        ..SrcIn::new("manual")
    };
    commit_observation(&mut c, &obs, &SrcRef::New(src), CommitOptions::new("person")).await?;
    drop(c);
    let after = hash_of(handler(ctx.clone(), one.clone()).await?);
    assert_ne!(
        after, before,
        "the new result did not change the state, so this test checks nothing"
    );
    let rows = count(s.pool(), pid).await?;
    assert_eq!(hash_of(handler(ctx.clone(), one.clone()).await?), after);
    assert_eq!(count(s.pool(), pid).await?, rows, "an unchanged follow-up wrote a row");

    // the old read now tries to store its state: refused, and the newer state stays
    let pack = ownhealth_rules::load_pack()?;
    let refused = ownhealth_rules::store_snapshot(&mut stale, pid, &old, &pack).await;
    let code = match &refused {
        Err(ownhealth_core::Error::Db(e)) => e.as_database_error().and_then(|d| d.code()).map(|c| c.to_string()),
        _ => None,
    };
    assert_eq!(code.as_deref(), Some("40001"), "{refused:?}");
    stale.rollback().await?;
    let stored: Option<String> = sqlx::query_scalar(
        "select body->>'state_hash' from state_snapshot where profile_id = $1 and body->>'as_of' = '2026-06-30'",
    )
    .bind(pid)
    .fetch_one(s.pool())
    .await?;
    assert_eq!(
        stored.as_deref(),
        after.as_str(),
        "the stale read replaced the newer state"
    );
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}
