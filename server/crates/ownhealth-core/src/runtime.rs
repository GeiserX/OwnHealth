//! Process-wide handles (`runtime.py`): settings, the pool and the blob store. The binary builds
//! one `Runtime` and hands clones to the HTTP state, the MCP service and the job workers.

use std::sync::Arc;

use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::blobs::BlobStore;
use crate::config::Settings;
use crate::jobs::JobContext;

#[derive(Debug, Clone)]
pub struct Runtime {
    pub settings: Arc<Settings>,
    pub pool: PgPool,
    pub blobs: BlobStore,
}

impl Runtime {
    /// Connect lazily (the first query opens the pool), so `serve` starts and `/readyz` reports a
    /// database that is not up yet instead of the process exiting.
    ///
    /// Every connection starts in read committed, whatever the database default is: the audit chain
    /// refuses rows from any other level (migrations/1250_audit_chain.sql). A read that needs one
    /// snapshot still sets repeatable read on its own transaction.
    pub fn new(settings: Settings) -> anyhow::Result<Runtime> {
        let options = settings
            .sqlx_url()
            .parse::<PgConnectOptions>()?
            .options([("default_transaction_isolation", "read committed")]);
        let pool = PgPoolOptions::new().max_connections(20).connect_lazy_with(options);
        Runtime::with_pool(settings, pool)
    }

    /// With OWNHEALTH_SECRETS_KEY set, the blob store seals every profile's files under that
    /// profile's key ([`BlobStore::for_settings`]).
    pub fn with_pool(settings: Settings, pool: PgPool) -> anyhow::Result<Runtime> {
        let blobs = BlobStore::for_settings(&settings)?;
        crate::access::set_env_majority(settings.age_of_majority);
        Ok(Runtime {
            settings: Arc::new(settings),
            pool,
            blobs,
        })
    }

    pub fn job_context(&self) -> JobContext {
        JobContext::new(self.pool.clone(), self.settings.clone(), self.blobs.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::{AuditEvent, write_audit};
    use crate::testing::TestDb;

    #[tokio::test]
    async fn the_pool_audits_reads_when_the_database_default_is_serializable() -> anyhow::Result<()> {
        let db = TestDb::new().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "alter database \"{}\" set default_transaction_isolation = 'serializable'",
            db.name
        )))
        .execute(&db.pool)
        .await?;
        let dir = tempfile::tempdir()?;
        let rt = Runtime::new(db.settings(dir.path())?)?;
        let mut tx = rt.pool.begin().await?;
        write_audit(&mut tx, &AuditEvent::new("system", "job", "read")).await?;
        tx.commit().await?;
        // a read that asks for its own snapshot still gets it
        let mut tx = rt.pool.begin().await?;
        sqlx::query("set transaction isolation level repeatable read")
            .execute(&mut *tx)
            .await?;
        let level: String = sqlx::query_scalar("show transaction_isolation")
            .fetch_one(&mut *tx)
            .await?;
        tx.rollback().await?;
        assert_eq!(level, "repeatable read");
        rt.pool.close().await;
        Ok(())
    }

    /// A request cancelled while its BEGIN is on the wire (a browser that navigates away) must not
    /// hand the pool a connection still inside that transaction. With sqlx-postgres 0.9.0 it did:
    /// the next request's caller lookup read inside it, and its own `set transaction isolation
    /// level` then failed with "must be called before any query".
    #[tokio::test]
    async fn a_begin_cancelled_on_the_wire_leaves_no_transaction_in_the_pool() -> anyhow::Result<()> {
        use futures::FutureExt;
        use sqlx::Connection;
        let db = TestDb::new().await?;
        // one connection, so every borrow below gets the one the cancelled BEGIN went out on
        let pool = PgPoolOptions::new().max_connections(1).connect(&db.url).await?;
        let mut conn = pool.acquire().await?;
        // the first poll sends BEGIN and waits for its answer; dropping it there is the cancel
        let answered = Connection::begin(&mut *conn).now_or_never().is_some();
        assert!(
            !answered,
            "BEGIN answered within its first poll, so nothing was cancelled"
        );
        drop(conn);
        // the next request reads on a plain connection first (the caller lookup) ...
        sqlx::query("select 1").execute(&pool).await?;
        // ... then its handler opens a transaction with its own snapshot
        let mut tx = pool.begin().await?;
        sqlx::query("set transaction isolation level repeatable read")
            .execute(&mut *tx)
            .await?;
        tx.rollback().await?;
        pool.close().await;
        Ok(())
    }
}
