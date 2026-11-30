//! Token-bound MCP write receipts and the lifetime document-read latch.

use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::Result;

pub struct TokenLock(Uuid);

/// The caller holds one transaction until the receipt, domain write, and audit are committed.
/// Document responses take the same lock before returning text or images.
pub async fn lock_token(conn: &mut PgConnection, token_id: Uuid) -> Result<TokenLock> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('ownhealth.mcp.token:' || $1::uuid::text, 0))")
        .bind(token_id)
        .execute(conn)
        .await?;
    Ok(TokenLock(token_id))
}

pub struct ReceiptKey<'a> {
    pub tool: &'a str,
    pub profile_id: Uuid,
    pub request_id: Uuid,
    pub fingerprint: &'a [u8; 32],
}

pub enum Receipt {
    New,
    Replay(Value),
    Conflict,
}

impl TokenLock {
    /// Call after resolving the current grant and authorizing this request.
    pub async fn receipt(&self, conn: &mut PgConnection, key: &ReceiptKey<'_>) -> Result<Receipt> {
        let stored: Option<(Vec<u8>, Value)> = sqlx::query_as(
            "select fingerprint, response from mcp_receipt \
             where token_id = $1 and tool = $2 and profile_id = $3 and request_id = $4",
        )
        .bind(self.0)
        .bind(key.tool)
        .bind(key.profile_id)
        .bind(key.request_id)
        .fetch_optional(conn)
        .await?;
        Ok(match stored {
            Some((digest, response)) if digest.as_slice() == key.fingerprint => Receipt::Replay(response),
            Some(_) => Receipt::Conflict,
            None => Receipt::New,
        })
    }

    /// Record an opaque receipt after applying or queueing the authorized change.
    pub async fn record(&self, conn: &mut PgConnection, key: &ReceiptKey<'_>, response: &Value) -> Result<()> {
        sqlx::query(
            "insert into mcp_receipt (token_id, tool, profile_id, request_id, fingerprint, response) \
             values ($1, $2, $3, $4, $5, $6::text::json)",
        )
        .bind(self.0)
        .bind(key.tool)
        .bind(key.profile_id)
        .bind(key.request_id)
        .bind(key.fingerprint.as_slice())
        .bind(serde_json::to_string(response)?)
        .execute(conn)
        .await?;
        Ok(())
    }

    pub async fn document_read(&self, conn: &mut PgConnection) -> Result<bool> {
        Ok(
            sqlx::query_scalar("select exists(select 1 from mcp_document_read where token_id = $1)")
                .bind(self.0)
                .fetch_one(conn)
                .await?,
        )
    }

    /// This state is durable across restarts and client sessions and expires with its token.
    pub async fn mark_document_read(&self, conn: &mut PgConnection) -> Result<()> {
        sqlx::query("insert into mcp_document_read (token_id) values ($1) on conflict do nothing")
            .bind(self.0)
            .execute(conn)
            .await?;
        Ok(())
    }
}
