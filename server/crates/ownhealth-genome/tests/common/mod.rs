//! Genome test fixtures (`tests/genome/conftest.py`): a throwaway database with the Rivera family,
//! a blob store in a temp dir, and Alex's synthetic WGS facts with a calls VCF and gVCF.
#![allow(dead_code)]

use std::sync::Arc;

use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::jobs::{EnqueueOptions, JobContext, enqueue, run_one};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::synthetic;
use serde_json::{Value, json};
use sqlx::PgConnection;
use sqlx::Postgres;
use sqlx::pool::PoolConnection;
use uuid::Uuid;

pub type R = anyhow::Result<()>;

pub struct Env {
    pub db: TestDb,
    pub dir: tempfile::TempDir,
    pub blobs: BlobStore,
    pub fam: Family,
}

pub async fn env() -> anyhow::Result<Env> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    drop(c);
    Ok(Env { db, dir, blobs, fam })
}

impl Env {
    pub async fn conn(&self) -> anyhow::Result<PoolConnection<Postgres>> {
        Ok(self.db.pool.acquire().await?)
    }

    pub fn profile(&self, slug: &str) -> Uuid {
        self.fam.profile(slug)
    }

    /// `synthetic.seed_genome` with the default file name.
    pub async fn seed(
        &self,
        conn: &mut PgConnection,
        slug: &str,
        facts: &Value,
        attachments: &[(String, String)],
    ) -> ownhealth_core::Result<(Uuid, ImportSummary)> {
        synthetic::seed_genome(
            conn,
            &self.blobs,
            self.fam.household_id,
            self.profile(slug),
            facts,
            attachments,
            "genome-facts.json",
            None,
        )
        .await
    }

    /// Alex's facts and raw files imported. Returns (document_id, facts, summary).
    pub async fn alex_genome(&self, conn: &mut PgConnection) -> anyhow::Result<(Uuid, Value, ImportSummary)> {
        let raw = synthetic::alex_raw_files()?;
        let (facts, attachments) = synthetic::with_files(
            &synthetic::alex_facts(),
            &self.blobs,
            ownhealth_core::blobs::BlobOwner::Profile(self.profile("alex")),
            &raw,
        )?;
        let (doc, summary) = self.seed(conn, "alex", &facts, &attachments).await?;
        Ok((doc, facts, summary))
    }

    /// Queue the import of the file of `document` again. No worker takes a job on a newer schema, so a trigger
    /// upgrades the database in the moment this one is taken.
    pub async fn import_that_meets_an_upgrade(
        &self,
        conn: &mut PgConnection,
        slug: &str,
        document: Uuid,
    ) -> anyhow::Result<(JobContext, i64)> {
        ownhealth_genome::register();
        let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
            .bind(document)
            .fetch_one(&mut *conn)
            .await?;
        let payload = json!({"blob_sha256": sha, "filename": "genome-facts.json",
                             "household_id": self.fam.household_id, "profile_id": self.profile(slug)});
        let job = enqueue(&mut *conn, "import.genome_facts", &payload, EnqueueOptions::default())
            .await?
            .ok_or_else(|| anyhow::anyhow!("not queued"))?;
        sqlx::raw_sql(
            "create function synthetic_upgrade() returns trigger language plpgsql as $$ begin \
             insert into schema_migrations (version, name, checksum) values (9999, 'future', 'synthetic'); \
             return null; end $$; \
             create trigger synthetic_upgrade after update of state on job for each row \
             when (new.state = 'running') execute function synthetic_upgrade()",
        )
        .execute(&mut *conn)
        .await?;
        let settings = Arc::new(self.db.settings(self.dir.path())?);
        Ok((JobContext::new(self.db.pool.clone(), settings, self.blobs.clone()), job))
    }
}

/// Run the next genome import, which must be `job`.
pub async fn run_import(ctx: &JobContext, job: i64) -> R {
    let kinds = ["import.genome_facts".to_string()];
    let ran = run_one(ctx, "core", Some(&kinds)).await?;
    assert_eq!(ran.map(|j| j.id), Some(job));
    Ok(())
}

/// The refused job is back in the queue with the attempt it had.
pub async fn assert_waits_for_a_newer_worker(conn: &mut PgConnection, job: i64) -> R {
    let (state, attempts, error): (String, i32, Option<String>) =
        sqlx::query_as("select state, attempts, last_error from job where id = $1")
            .bind(job)
            .fetch_one(conn)
            .await?;
    assert_eq!((state.as_str(), attempts), ("queued", 0), "{error:?}");
    assert!(
        error.as_deref().is_some_and(|e| e.starts_with("SchemaNewerError")),
        "{error:?}"
    );
    Ok(())
}

/// Control: take the upgrade back and run the same job on the schema this process knows. Returns its result.
pub async fn run_import_without_the_upgrade(
    conn: &mut PgConnection,
    ctx: &JobContext,
    job: i64,
) -> anyhow::Result<Value> {
    sqlx::raw_sql("drop trigger synthetic_upgrade on job; delete from schema_migrations where version = 9999")
        .execute(&mut *conn)
        .await?;
    run_import(ctx, job).await?;
    let (state, result): (String, Option<Value>) = sqlx::query_as("select state, result from job where id = $1")
        .bind(job)
        .fetch_one(conn)
        .await?;
    let result = result.unwrap_or_default();
    assert_eq!(state, "done", "{result}");
    Ok(result)
}

pub async fn count(conn: &mut PgConnection, table: &str, profile: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select count(*) from {table} where profile_id = $1"
    )))
    .bind(profile)
    .fetch_one(conn)
    .await?)
}

/// The fact of `doc` whose gene is `gene`.
pub fn fact_mut<'a>(doc: &'a mut Value, gene: &str) -> &'a mut Value {
    let facts = doc["facts"].as_array_mut().into_iter().flatten();
    let mut hit = None;
    for f in facts {
        if f.get("gene").and_then(Value::as_str) == Some(gene) {
            hit = Some(f);
            break;
        }
    }
    hit.unwrap_or_else(|| panic!("no {gene} fact"))
}
