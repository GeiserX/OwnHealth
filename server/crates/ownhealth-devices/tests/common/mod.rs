//! Lane D fixtures: a throwaway database with the Rivera family, a blob store in a temp dir, a job
//! context with a test secrets key, and a source helper. Synthetic data only.
#![allow(dead_code)]

use std::sync::Arc;

use ownhealth_core::blobs::{BlobOwner, BlobStore, REMOVE_UPLOAD_JOB};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::documents::{StoredFile, dispatch_upload};
use ownhealth_core::jobs::{self, JobContext, JobError};
use ownhealth_core::sources::{self, NewSource, Source};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use uuid::Uuid;

pub type R = anyhow::Result<()>;

/// 32 bytes of 'L', base64: a test key, never a real one.
pub const TEST_SECRETS_KEY: &str = "TExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTEw=";

pub struct Env {
    pub db: TestDb,
    pub dir: tempfile::TempDir,
    pub blobs: BlobStore,
    pub ctx: JobContext,
    pub fam: Family,
}

impl Env {
    pub async fn new() -> anyhow::Result<Env> {
        ownhealth_ingest_structured::register();
        ownhealth_devices::register();
        ownhealth_core::sources::register();
        // a released upload goes through its removal job (`blobs::queue_removal`), which drains with the rest
        ownhealth_auth::register();
        let db = TestDb::new().await?;
        let dir = tempfile::tempdir()?;
        let mut settings = db.settings(dir.path())?;
        settings.secrets_key = Some(TEST_SECRETS_KEY.into());
        let blobs = BlobStore::for_settings(&settings)?;
        let ctx = JobContext::new(db.pool.clone(), Arc::new(settings), blobs.clone());
        let mut c = db.pool.acquire().await?;
        let fam = create_rivera_family(&mut c, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?;
        Ok(Env {
            db,
            dir,
            blobs,
            ctx,
            fam,
        })
    }

    pub async fn source(
        &self,
        kind: &str,
        slug: Option<&str>,
        config: Value,
        secret_id: Option<Uuid>,
    ) -> anyhow::Result<Source> {
        let mut c = self.db.pool.acquire().await?;
        let id = sources::create_source(
            &mut c,
            &NewSource {
                profile_id: slug.map(|s| self.fam.profile(s)),
                config,
                secret_id,
                ..NewSource::new(self.fam.household_id, kind, "test inbox")
            },
        )
        .await?;
        sources::get_source(&mut c, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no source"))
    }

    pub async fn count(&self, sql: &str, profile: Uuid) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .bind(profile)
            .fetch_one(&self.db.pool)
            .await?)
    }
}

/// How the job of an export ZIP ended, and what it left.
pub struct Ended {
    pub state: String,
    pub error: Option<String>,
    /// How many `job_failed` items tell somebody that the import failed.
    pub told: i64,
    pub zip_left: bool,
}

/// Upload `archive`, whose result has its details under `flag`, and stop its worker on the last attempt. With
/// `saved`, that is after the commit that saved the result and before the import let go of the ZIP; without
/// it, the job holds only progress. The lease is `expired`, or the worker records a failure: the import's own
/// error, or a lost connection.
pub async fn stop_on_the_last_attempt(
    env: &Env,
    flag: &str,
    archive: &[u8],
    saved: bool,
    expired: bool,
) -> anyhow::Result<Ended> {
    let pool = &env.db.pool;
    let profile = env.fam.profile("lucia");
    let owner = BlobOwner::Profile(profile);
    let sha = env.blobs.put_bytes(owner, archive)?;
    let file = StoredFile {
        filename: "export.zip".into(),
        sha256: sha.clone(),
        size: archive.len() as i64,
    };
    let mut conn = pool.acquire().await?;
    let answer = dispatch_upload(&mut conn, &env.blobs, env.fam.household_id, profile, &[file], None).await?;
    drop(conn);
    let id = answer["items"][0]["job_id"].as_i64().expect("import job");
    let kind: String = sqlx::query_scalar("update job set max_attempts = 1 where id = $1 returning kind")
        .bind(id)
        .fetch_one(pool)
        .await?;
    let last = jobs::claim(pool, "core", &env.ctx.worker_id, Some(std::slice::from_ref(&kind)))
        .await?
        .expect("claimed import");
    assert_eq!((last.id, last.attempts), (id, last.max_attempts));

    let mut lost = JobError::permanent("the connection was lost after the commit");
    if saved {
        let handler = jobs::handler_for(&kind).expect("import handler");
        if let Err(refused) = handler(env.ctx.clone(), last.clone()).await {
            lost = refused;
        }
        // as an older version left it at the commit: the ZIP is not let go yet
        sqlx::query("delete from job where kind = $1")
            .bind(REMOVE_UPLOAD_JOB)
            .execute(pool)
            .await?;
        sqlx::query("update job set payload = payload - 'upload_released' where id = $1")
            .bind(id)
            .execute(pool)
            .await?;
    } else {
        sqlx::query("update job set result = $2 where id = $1")
            .bind(id)
            .bind(json!({"accepted": 1, flag: {"members": 1}}))
            .execute(pool)
            .await?;
    }
    let before: Value = sqlx::query_scalar("select result from job where id = $1 and result is not null")
        .bind(id)
        .fetch_one(pool)
        .await?;
    assert_eq!(before[flag]["files_imported"].is_number(), saved, "{before}");
    assert!(env.blobs.exists(owner, &sha), "the ZIP went too early");

    if expired {
        sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
            .bind(id)
            .execute(pool)
            .await?;
        assert_eq!(jobs::reap_expired(pool).await?, 1);
    } else {
        jobs::fail(pool, &last, &lost, &env.ctx.worker_id).await?;
    }
    let (state, result, error): (String, Value, Option<String>) =
        sqlx::query_as("select state, result, last_error from job where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?;
    assert_eq!(result, before, "the job keeps its result");
    let told: i64 = sqlx::query_scalar("select count(*) from review_item where kind = 'job_failed'")
        .fetch_one(pool)
        .await?;
    jobs::drain(&env.ctx, "core", 5, Some(&[REMOVE_UPLOAD_JOB.to_string()])).await?;
    Ok(Ended {
        state,
        error,
        told,
        zip_left: env.blobs.exists(owner, &sha),
    })
}
