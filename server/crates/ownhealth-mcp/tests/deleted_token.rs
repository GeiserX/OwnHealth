//! A token deleted while its call runs (its login closed, or its last profile was deleted): the call is
//! refused as a lost permission, never answered as an internal error, and the refusal names no profile.

mod common;

use common::*;
use serde_json::json;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

/// Delete the token in `tx`, where a call of it already waits for a lock, and let that call go on.
async fn delete_token(mut tx: Transaction<'_, Postgres>, token_id: Uuid) -> R {
    sqlx::query("delete from api_token where id = $1")
        .bind(token_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn backend(tx: &mut Transaction<'_, Postgres>) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await?)
}

/// How many refusals of the token the audit log has.
async fn denied(w: &World, token_id: Uuid) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("select count(*) from audit_event where token_id = $1 and result_kind = 'denied'")
            .bind(token_id)
            .fetch_one(&w.db.pool)
            .await?,
    )
}

/// What the token's next call waits for: its own row at the token check when it never called before, else
/// its call bucket.
async fn hold(tx: &mut Transaction<'_, Postgres>, first_call: bool, token_id: Uuid) -> R {
    let sql = if first_call {
        "select 1 from api_token where id = $1 for update"
    } else {
        "select 1 from mcp_rate where token_id = $1 for update"
    };
    let held = sqlx::query(sql).bind(token_id).execute(&mut **tx).await?;
    anyhow::ensure!(held.rows_affected() == 1, "nothing to hold");
    Ok(())
}

/// Call a tool with a token that is deleted before the call is admitted.
async fn call_unadmitted(case: &str, first_call: bool) -> R {
    let w = world().await?;
    let token = w.tok().await?;
    let token_id = w.token_id(&token).await?;
    let mcp = w.connect(&token).await?;
    let args = json!({"profile": "alex"});
    if !first_call {
        mcp.call_tool("get_health_status", args.clone()).await?.ok();
    }
    let mut deleting = w.db.pool.begin().await?;
    hold(&mut deleting, first_call, token_id).await?;
    let holder = backend(&mut deleting).await?;
    let call = mcp.call_tool("get_health_status", args);
    tokio::pin!(call);
    until_it_waits(&w, holder, call.as_mut(), case).await?;
    let (deleted, answer) = tokio::join!(delete_token(deleting, token_id), call);
    deleted?;
    let answer = answer?;
    assert_eq!(answer.err()["code"], "scope_missing", "{case}: {}", answer.raw);
    assert!(!answer.raw.to_string().contains("alex"), "{case}: {}", answer.raw);
    assert_eq!(denied(&w, token_id).await?, 1, "{case} is audited");
    Ok(())
}

#[tokio::test]
async fn a_first_tool_call_whose_token_is_deleted_before_it_is_admitted_is_refused() -> R {
    call_unadmitted("a first call", true).await
}

#[tokio::test]
async fn a_later_tool_call_whose_token_is_deleted_before_it_is_admitted_is_refused() -> R {
    call_unadmitted("a later call", false).await
}

/// Read a resource with a token that is deleted before the read is admitted.
async fn read_unadmitted(case: &str, first_call: bool) -> R {
    let w = world().await?;
    let token = w.tok().await?;
    let token_id = w.token_id(&token).await?;
    let mcp = w.connect(&token).await?;
    if !first_call {
        mcp.read_text("ownhealth://profiles").await?;
    }
    let mut deleting = w.db.pool.begin().await?;
    hold(&mut deleting, first_call, token_id).await?;
    let holder = backend(&mut deleting).await?;
    let call = mcp.read_resource("ownhealth://profile/alex/status");
    tokio::pin!(call);
    until_it_waits(&w, holder, call.as_mut(), case).await?;
    let (deleted, answer) = tokio::join!(delete_token(deleting, token_id), call);
    deleted?;
    let e = answer.expect_err(case);
    assert_eq!(
        (e.code, e.message.as_str()),
        (-32602, "Resource not available to this token (scope_missing)."),
        "{case}"
    );
    assert_eq!(denied(&w, token_id).await?, 1, "{case} is audited");
    Ok(())
}

#[tokio::test]
async fn a_first_read_whose_token_is_deleted_before_it_is_admitted_is_not_available() -> R {
    read_unadmitted("a first read", true).await
}

#[tokio::test]
async fn a_later_read_whose_token_is_deleted_before_it_is_admitted_is_not_available() -> R {
    read_unadmitted("a later read", false).await
}

/// Read `uri` with a token that is deleted while the read waits to be counted; `throttled` empties its
/// call bucket first.
async fn read_uncounted(uri: &str, throttled: bool) -> R {
    let w = world().await?;
    let token = w.tok().await?;
    let token_id = w.token_id(&token).await?;
    let mcp = w.connect(&token).await?;
    mcp.read_text("ownhealth://profiles").await?;
    if throttled {
        sqlx::query("update mcp_rate set tokens = 0, updated_at = now() + interval '1 hour' where token_id = $1")
            .bind(token_id)
            .execute(&w.db.pool)
            .await?;
    }
    // tomorrow's counter too, for a run that passes midnight
    sqlx::query(
        "insert into mcp_usage (token_id, day, calls, facts, bytes, lookups, proposals) \
         select token_id, day + 1, 0, 0, 0, 0, 0 from mcp_usage where token_id = $1",
    )
    .bind(token_id)
    .execute(&w.db.pool)
    .await?;
    let mut deleting = w.db.pool.begin().await?;
    let held = sqlx::query("select 1 from mcp_usage where token_id = $1 for update")
        .bind(token_id)
        .execute(&mut *deleting)
        .await?;
    anyhow::ensure!(held.rows_affected() == 2, "nothing to hold");
    let holder = backend(&mut deleting).await?;
    let call = mcp.read_resource(uri);
    tokio::pin!(call);
    until_it_waits(&w, holder, call.as_mut(), uri).await?;
    let (deleted, answer) = tokio::join!(delete_token(deleting, token_id), call);
    deleted?;
    let e = answer.expect_err(uri);
    assert_eq!(
        (e.code, e.message.as_str()),
        (-32602, "Resource not available to this token (scope_missing).")
    );
    assert_eq!(denied(&w, token_id).await?, 1, "the read is audited");
    Ok(())
}

#[tokio::test]
async fn a_refused_read_whose_token_is_deleted_before_it_is_counted_is_not_available() -> R {
    read_uncounted("ownhealth://profile/carmen/status", false).await
}

#[tokio::test]
async fn an_answered_read_whose_token_is_deleted_before_it_is_counted_is_not_available() -> R {
    read_uncounted("ownhealth://profile/alex/status", false).await
}

#[tokio::test]
async fn a_throttled_read_whose_token_is_deleted_before_it_is_counted_is_not_told_to_retry() -> R {
    read_uncounted("ownhealth://profile/alex/status", true).await
}
