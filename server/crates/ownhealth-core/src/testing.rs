//! Test helpers (feature `testing`, and this crate's own tests): a throwaway migrated database in
//! the shared test Postgres (`scripts/test-db.sh`, 127.0.0.1:55432), dropped when the `TestDb`
//! goes out of scope. Never touches another database.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection, PgPool};

use crate::config::Settings;

/// How many times a call began to wait for each keyring lock file (`keyfile::lock`).
static KEYRING_WAITS: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Mutex::default);

/// Called by `keyfile::lock` when it finds `lock` held and starts to wait for it.
pub(crate) fn note_keyring_wait(lock: &Path) {
    if let Ok(mut waits) = KEYRING_WAITS.lock() {
        *waits.entry(lock.to_path_buf()).or_default() += 1;
    }
}

/// A pause point a test arms for one key (a row id): a call that reaches [`checkpoint`] with that
/// key signals `arrived` and waits for `resume`, so the test can commit another transaction between
/// two statements of the call. Unarmed keys pass straight through, so tests running alongside are
/// never paused.
#[derive(Default)]
pub struct Checkpoint {
    pub arrived: tokio::sync::Notify,
    pub resume: tokio::sync::Notify,
}

/// The armed pause points, by (name, key).
type Checkpoints = HashMap<(&'static str, uuid::Uuid), std::sync::Arc<Checkpoint>>;

static CHECKPOINTS: LazyLock<Mutex<Checkpoints>> = LazyLock::new(Mutex::default);

/// Arm pause point `name` for `key`; [`disarm`] removes it.
pub fn arm(name: &'static str, key: uuid::Uuid) -> std::sync::Arc<Checkpoint> {
    let cp = std::sync::Arc::new(Checkpoint::default());
    if let Ok(mut all) = CHECKPOINTS.lock() {
        all.insert((name, key), cp.clone());
    }
    cp
}

/// Remove pause point `name` for `key`.
pub fn disarm(name: &'static str, key: uuid::Uuid) {
    if let Ok(mut all) = CHECKPOINTS.lock() {
        all.remove(&(name, key));
    }
}

/// Wait until a call reaches pause point `name` for `key` (armed as `cp`), and fail instead of
/// hanging when the call `task` ends first or `limit` passes: the point is disarmed, a call still
/// running is stopped, and the error says which happened and what the call returned.
pub async fn reached<T: std::fmt::Debug>(
    name: &'static str,
    key: uuid::Uuid,
    cp: &Checkpoint,
    task: &mut tokio::task::JoinHandle<T>,
    limit: std::time::Duration,
) -> anyhow::Result<()> {
    tokio::select! {
        () = cp.arrived.notified() => Ok(()),
        done = &mut *task => {
            disarm(name, key);
            anyhow::bail!("{name}: the call ended before its pause point: {done:?}")
        }
        () = tokio::time::sleep(limit) => {
            disarm(name, key);
            task.abort();
            anyhow::bail!("{name}: no call reached its pause point within {limit:?}")
        }
    }
}

/// Called by production code at pause point `name` for `key`: waits there while a test holds it.
pub(crate) async fn checkpoint(name: &'static str, key: uuid::Uuid) {
    let armed = CHECKPOINTS.lock().ok().and_then(|all| all.get(&(name, key)).cloned());
    if let Some(cp) = armed {
        cp.arrived.notify_one();
        cp.resume.notified().await;
    }
}

/// How many calls so far began to wait for the keyring lock file `lock`: a test that holds the lock
/// learns when another call is blocked on it, without a timer.
pub fn keyring_waits(lock: &Path) -> usize {
    KEYRING_WAITS
        .lock()
        .map(|waits| waits.get(lock).copied().unwrap_or_default())
        .unwrap_or_default()
}

pub const DEFAULT_ADMIN_URL: &str = "postgres://postgres:postgres@127.0.0.1:55432/postgres";

/// `OWNHEALTH_TEST_ADMIN_URL`, the same variable the Python tests read.
pub fn admin_url() -> String {
    std::env::var("OWNHEALTH_TEST_ADMIN_URL").unwrap_or_else(|_| DEFAULT_ADMIN_URL.into())
}

fn url_for(db: &str) -> String {
    let admin = admin_url();
    let base = admin.rsplit_once('/').map_or(admin.as_str(), |(b, _)| b);
    format!("{base}/{db}")
}

#[derive(Debug)]
pub struct TestDb {
    pub name: String,
    pub url: String,
    pub pool: PgPool,
}

impl TestDb {
    /// A fresh database with every migration applied.
    pub async fn new() -> anyhow::Result<TestDb> {
        let db = TestDb::empty().await?;
        crate::migrate::migrate_embedded(&db.pool).await?;
        Ok(db)
    }

    /// A fresh database with no tables (for migration tests).
    pub async fn empty() -> anyhow::Result<TestDb> {
        let name = format!("oh_test_{}", crate::ids::token_hex(6));
        let mut admin = PgConnection::connect(&admin_url())
            .await
            .map_err(|e| anyhow::anyhow!("test Postgres not reachable: run scripts/test-db.sh ({e})"))?;
        sqlx::query(sqlx::AssertSqlSafe(format!("create database \"{name}\"")))
            .execute(&mut admin)
            .await?;
        admin.close().await?;
        let url = url_for(&name);
        let pool = PgPoolOptions::new().max_connections(10).connect(&url).await?;
        Ok(TestDb { name, url, pool })
    }

    /// Settings pointing at this database, with dev auth on, jobs off and blobs under `data_dir`, and
    /// an OWNHEALTH_SECRETS_KEY made at run time (so a Runtime on them seals profile blobs, as the app
    /// does). A test that needs the same key twice copies `secrets_key`.
    pub fn settings(&self, data_dir: &Path) -> anyhow::Result<Settings> {
        let mut env: HashMap<String, String> = HashMap::new();
        env.insert("OWNHEALTH_SECRETS_KEY".into(), random_secrets_key());
        env.insert("OWNHEALTH_DATABASE_URL".into(), self.url.clone());
        env.insert("OWNHEALTH_DATA_DIR".into(), data_dir.display().to_string());
        env.insert("OWNHEALTH_DEV_AUTH".into(), "1".into());
        env.insert("OWNHEALTH_RUN_JOBS".into(), "0".into());
        Ok(Settings::from(&env)?)
    }
}

/// A new OWNHEALTH_SECRETS_KEY value: 32 random bytes in base64, made at run time so no key is
/// ever written in a file.
pub fn random_secrets_key() -> String {
    let mut key = [0u8; 32];
    rand::fill(&mut key[..]);
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, key)
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let name = self.name.clone();
        // Drop may run on the test runtime thread, which this blocks, so connections still out of the
        // pool cannot come back: `with (force)` ends them instead of waiting for a pool close.
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                return;
            };
            rt.block_on(async move {
                if let Ok(mut admin) = PgConnection::connect(&admin_url()).await {
                    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                        "drop database if exists \"{name}\" with (force)"
                    )))
                    .execute(&mut admin)
                    .await;
                    let _ = admin.close().await;
                }
            });
        })
        .join();
    }
}

/// The store writers with the signatures they had before claims, for a test that writes into a store
/// no other transaction sees. Production code calls the claimed writers (`write_bytes`,
/// `write_reader`, `write_async`, `write_file`, `rekey_claimed`); `tests/blob_claims.rs` fails a
/// source outside this file that calls one of these.
impl crate::blobs::BlobStore {
    /// [`crate::blobs::BlobStore::write_bytes`] without a claim.
    pub fn put_bytes(&self, owner: crate::blobs::BlobOwner, data: &[u8]) -> Result<String, crate::blobs::BlobError> {
        self.write_bytes(
            &crate::blobs::Claim::unclaimed("a test writes into its own store"),
            owner,
            data,
        )
    }

    /// [`crate::blobs::BlobStore::write_reader`] without a claim.
    pub fn put_reader(
        &self,
        owner: crate::blobs::BlobOwner,
        reader: impl std::io::Read,
    ) -> Result<(String, u64), crate::blobs::BlobError> {
        self.write_reader(
            &crate::blobs::Claim::unclaimed("a test writes into its own store"),
            owner,
            reader,
        )
    }

    /// [`crate::blobs::BlobStore::write_async`] without a claim.
    pub async fn put_async(
        &self,
        owner: crate::blobs::BlobOwner,
        reader: impl tokio::io::AsyncRead + Unpin,
    ) -> Result<(String, u64), crate::blobs::BlobError> {
        self.write_async(
            &crate::blobs::Claim::unclaimed("a test writes into its own store"),
            owner,
            reader,
        )
        .await
    }

    /// [`crate::blobs::BlobStore::write_file`] without a claim.
    pub fn put_file(
        &self,
        owner: crate::blobs::BlobOwner,
        path: &Path,
    ) -> Result<(String, u64), crate::blobs::BlobError> {
        self.write_file(
            &crate::blobs::Claim::unclaimed("a test writes into its own store"),
            owner,
            path,
        )
    }

    /// [`crate::blobs::BlobStore::rekey_claimed`] without a claim.
    pub fn rekey(
        &self,
        from: crate::blobs::BlobOwner,
        to: crate::blobs::BlobOwner,
        sha256: &str,
    ) -> Result<bool, crate::blobs::BlobError> {
        self.rekey_claimed(
            &crate::blobs::Claim::unclaimed("a test writes into its own store"),
            from,
            to,
            sha256,
        )
    }
}

/// A notes source gate that opens every source, for tests that write as a profile's owner.
pub struct OpensEverySource;

impl crate::notes::SourceGate for OpensEverySource {
    fn openable<'a>(
        &'a self,
        _: &'a mut PgConnection,
        ids: &'a [String],
        _: crate::notes::SourceUse,
    ) -> futures::future::BoxFuture<'a, crate::Result<std::collections::HashSet<String>>> {
        Box::pin(async move { Ok(ids.iter().cloned().collect()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A call that ends before its pause point, or never reaches it, fails the wait at once or at
    /// the limit, instead of hanging the test; a call that reaches it passes (#305 review round 4).
    #[tokio::test]
    async fn a_wait_for_a_pause_point_never_hangs() {
        const POINT: &str = "testing.reached";
        let key = uuid::Uuid::new_v4();
        let cp = arm(POINT, key);
        let mut ended = tokio::spawn(async { "failed early" });
        let err = reached(POINT, key, &cp, &mut ended, Duration::from_secs(30))
            .await
            .expect_err("the call ended first");
        assert!(err.to_string().contains("failed early"), "{err}");
        assert!(
            CHECKPOINTS.lock().expect("lock").get(&(POINT, key)).is_none(),
            "disarmed"
        );

        let cp = arm(POINT, key);
        let mut idle = tokio::spawn(std::future::pending::<()>());
        let err = reached(POINT, key, &cp, &mut idle, Duration::from_millis(50))
            .await
            .expect_err("nothing reached the point");
        assert!(err.to_string().contains("within"), "{err}");
        assert!(idle.await.expect_err("stopped").is_cancelled());

        let cp = arm(POINT, key);
        let mut call = tokio::spawn(async move { checkpoint(POINT, key).await });
        reached(POINT, key, &cp, &mut call, Duration::from_secs(30))
            .await
            .expect("the call reached its point");
        cp.resume.notify_one();
        call.await.expect("the call finishes");
        disarm(POINT, key);
    }
}
