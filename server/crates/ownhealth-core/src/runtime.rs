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
        let pool = Runtime::lazy_pool(&settings)?;
        Runtime::with_pool(settings, pool)
    }

    /// The pool of [`Runtime::new`] alone, for a command that reads the database and no file: a blob store
    /// creates its folders when it opens, and does not open on a disk that refuses them.
    pub fn lazy_pool(settings: &Settings) -> anyhow::Result<PgPool> {
        let options = settings
            .sqlx_url()
            .parse::<PgConnectOptions>()?
            .options([("default_transaction_isolation", "read committed")]);
        Ok(PgPoolOptions::new().max_connections(20).connect_lazy_with(options))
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

    /// A small TCP proxy between the test pool and Postgres that forwards client bytes freely and
    /// holds server replies back whenever its gate is closed.
    struct ReplyGateProxy {
        url: String,
        gate: tokio::sync::watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    impl ReplyGateProxy {
        async fn start(upstream_url: &str) -> anyhow::Result<Self> {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::{TcpListener, TcpStream};

            let mut proxy_url = url::Url::parse(upstream_url)?;
            let upstream_host = proxy_url
                .host_str()
                .ok_or_else(|| anyhow::anyhow!("test database URL has no host"))?
                // An IPv6 host comes back as "[::1]"; the socket address needs it bare.
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned();
            let upstream_port = proxy_url.port().unwrap_or(5432);

            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let local_addr = listener.local_addr()?;
            proxy_url.set_host(Some("127.0.0.1"))?;
            proxy_url
                .set_port(Some(local_addr.port()))
                .map_err(|()| anyhow::anyhow!("could not rewrite test database URL port"))?;

            let (gate_tx, gate_rx) = tokio::sync::watch::channel(true);
            let task = tokio::spawn(async move {
                while let Ok((client, _)) = listener.accept().await {
                    let upstream_addr = (upstream_host.clone(), upstream_port);
                    let mut rx = gate_rx.clone();
                    tokio::spawn(async move {
                        let Ok(upstream) = TcpStream::connect(upstream_addr).await else {
                            return;
                        };
                        let (mut client_read, mut client_write) = client.into_split();
                        let (mut upstream_read, mut upstream_write) = upstream.into_split();

                        let c2s = tokio::spawn(async move {
                            let _ = tokio::io::copy(&mut client_read, &mut upstream_write).await;
                        });
                        let s2c = tokio::spawn(async move {
                            let mut buf = [0u8; 8192];
                            while let Ok(n) = upstream_read.read(&mut buf).await {
                                if n == 0 {
                                    break;
                                }
                                if rx.wait_for(|open| *open).await.is_err() {
                                    break;
                                }
                                if client_write.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        });

                        let _ = tokio::join!(c2s, s2c);
                    });
                }
            });

            Ok(Self {
                url: proxy_url.to_string(),
                gate: gate_tx,
                task,
            })
        }

        fn block_replies(&self) {
            let _ = self.gate.send(false);
        }

        fn allow_replies(&self) {
            let _ = self.gate.send(true);
        }
    }

    impl Drop for ReplyGateProxy {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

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
        let proxy = ReplyGateProxy::start(&db.url).await?;
        // one connection, so every borrow below gets the one the cancelled BEGIN went out on
        let pool = PgPoolOptions::new().max_connections(1).connect(&proxy.url).await?;
        let mut conn = pool.acquire().await?;
        // hold server replies back so the first poll sends BEGIN and cannot receive its answer
        proxy.block_replies();
        // the first poll sends BEGIN and waits for its answer; dropping it there is the cancel
        let answered = Connection::begin(&mut *conn).now_or_never().is_some();
        assert!(
            !answered,
            "BEGIN answered within its first poll, so nothing was cancelled"
        );
        drop(conn);
        proxy.allow_replies();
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
