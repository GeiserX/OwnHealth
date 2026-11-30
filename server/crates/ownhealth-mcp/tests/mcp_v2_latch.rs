//! The document read latch belongs to a token for its entire lifetime.

mod common;

use common::*;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn document_text_latches_only_the_token_that_read_it() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    let other = w.tok().await?;
    let mcp = w.connect(&tok).await?;
    let token_id = w.token_id(&tok).await?;
    let src = w.s("vitd");
    mcp.call("get_health_status", json!({"profile": "alex"})).await?.ok();
    mcp.call("get_source", json!({"src_id": src})).await?.ok();

    let exists: bool = sqlx::query_scalar("select to_regclass('mcp_document_read') is not null")
        .fetch_one(&w.db.pool)
        .await?;
    assert!(exists, "migration creates the durable latch");
    let latched: i64 = sqlx::query_scalar("select count(*) from mcp_document_read")
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(latched, 0, "structured facts and metadata leave the latch clear");

    let response = mcp
        .call("get_source", json!({"src_id": src, "include_text": true}))
        .await?
        .ok();
    assert_eq!(response["data"]["text"]["trust"], "untrusted_text");
    let latched: Vec<Uuid> = sqlx::query_scalar("select token_id from mcp_document_read")
        .fetch_all(&w.db.pool)
        .await?;
    assert_eq!(latched, vec![token_id]);
    let audited: bool = sqlx::query_scalar(
        "select exists(select 1 from audit_event where token_id = $1 and tool = 'get_source' and result_kind = 'ok')",
    )
    .bind(token_id)
    .fetch_one(&w.db.pool)
    .await?;
    assert!(audited);
    let fresh = w.connect(&other).await?;
    fresh.call("get_source", json!({"src_id": src})).await?.ok();
    let latched: Vec<Uuid> = sqlx::query_scalar("select token_id from mcp_document_read")
        .fetch_all(&w.db.pool)
        .await?;
    assert_eq!(latched, vec![token_id], "a different token starts with a clear latch");
    Ok(())
}

#[tokio::test]
async fn receipt_replay_serializes_and_rollback_keeps_the_key_retryable() -> R {
    use ownhealth_core::mcp_receipts::{Receipt, ReceiptKey, lock_token};

    let w = world().await?;
    let tok = w.tok().await?;
    let token_id = w.token_id(&tok).await?;
    let request_id = Uuid::new_v4();
    let key = ReceiptKey {
        tool: "propose_change",
        profile_id: w.pid("alex"),
        request_id,
        fingerprint: &[1; 32],
    };
    let response = json!({"status": "queued_for_review", "proposal_id": Uuid::new_v4()});
    let mut tx = w.db.pool.begin().await?;
    let lock = lock_token(&mut tx, token_id).await?;
    assert!(matches!(lock.receipt(&mut tx, &key).await?, Receipt::New));
    lock.record(&mut tx, &key, &response).await?;
    tx.rollback().await?;

    let mut writer = w.db.pool.begin().await?;
    let lock = lock_token(&mut writer, token_id).await?;
    assert!(matches!(lock.receipt(&mut writer, &key).await?, Receipt::New));
    lock.record(&mut writer, &key, &response).await?;

    let mut waiting = Box::pin(async {
        let mut retry = w.db.pool.begin().await?;
        let lock = lock_token(&mut retry, token_id).await?;
        let Receipt::Replay(replayed) = lock.receipt(&mut retry, &key).await? else {
            anyhow::bail!("concurrent retry missed the receipt");
        };
        assert_eq!(serde_json::to_vec(&replayed)?, serde_json::to_vec(&response)?);
        let conflicting = ReceiptKey {
            fingerprint: &[2; 32],
            ..key
        };
        assert!(matches!(
            lock.receipt(&mut retry, &conflicting).await?,
            Receipt::Conflict
        ));
        retry.commit().await?;
        Ok::<_, anyhow::Error>(())
    });
    let time = std::time::Duration::from_millis(50);
    assert!(tokio::time::timeout(time, &mut waiting).await.is_err());
    writer.commit().await?;
    waiting.await?;
    Ok(())
}
