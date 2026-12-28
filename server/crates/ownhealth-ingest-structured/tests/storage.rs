//! An Apple Health import without enough disk space: it waits with a message that names the volume,
//! leaves nothing behind, keeps the uploaded file and, once there is space, gives exactly one result.
//!
//! The free space is injected (`BlobStore::with_spaces`), and PostgreSQL's full disk is a trigger, so the
//! logic runs everywhere.
//! [`a_disk_that_really_fills_up`] runs on a small disk of its own: `scripts/small-disk.sh`.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{Env, R, ZIP, family, store_doc};
use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::demo::Family;
use ownhealth_core::documents::{StoredFile, dispatch_upload};
use ownhealth_core::jobs::{EnqueueOptions, JobContext, enqueue, run_one, storage_wait_seconds};
use ownhealth_core::storage::{Space, Spaces};
use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
use serde_json::{Value, json};

const MB: u64 = 1024 * 1024;
const PLENTY: u64 = 1 << 40;
const KIND: &str = "import.apple_health";
const FILENAME: &str = "lucia-export.zip";

/// More than one batch of samples, and two ECG recordings.
fn export() -> anyhow::Result<Vec<u8>> {
    let mut buf = std::io::Cursor::new(Vec::new());
    write_export_to(
        &mut buf,
        &ExportSpec {
            days: 40,
            hr_every_min: 5,
            ecg_count: 2,
            ..ExportSpec::default()
        },
    )?;
    Ok(buf.into_inner())
}

fn spaces(temporary: u64, documents: u64, shared: bool) -> Spaces {
    Spaces {
        temporary: Space {
            volume: 1,
            free: temporary,
        },
        documents: Space {
            volume: if shared { 1 } else { 2 },
            free: documents,
        },
    }
}

struct Case {
    env: Env,
    fam: Family,
    job: i64,
    sha: String,
}

impl Case {
    /// The export uploaded for Alex, its import queued: from the stored file as an upload queues it, or
    /// for a document that exists already.
    async fn new(env: Env, document: bool) -> anyhow::Result<Case> {
        let data = export()?;
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let alex = fam.profile("alex");
        let sha = env.blobs.put_bytes(BlobOwner::Profile(alex), &data)?;
        let job = if document {
            let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, FILENAME, ZIP).await?;
            let payload = json!({"document_id": doc, "profile_id": alex, "household_id": fam.household_id});
            enqueue(&mut tx, KIND, &payload, EnqueueOptions::default()).await?
        } else {
            let file = StoredFile {
                filename: FILENAME.into(),
                sha256: sha.clone(),
                size: data.len() as i64,
            };
            let out = dispatch_upload(&mut tx, &env.blobs, fam.household_id, alex, &[file], None).await?;
            out["items"][0]["job_id"].as_i64()
        };
        tx.commit().await?;
        let job = job.expect("queued import");
        Ok(Case { env, fam, job, sha })
    }

    fn context(&self, blobs: BlobStore) -> anyhow::Result<JobContext> {
        let settings = Arc::new(self.env.db.settings(self.env.dir.path())?);
        Ok(JobContext::new(self.env.db.pool.clone(), settings, blobs))
    }

    async fn run(&self, blobs: BlobStore) -> anyhow::Result<bool> {
        let ran = run_one(&self.context(blobs)?, "core", Some(&[KIND.into()])).await?;
        Ok(ran.is_some())
    }

    async fn count(&self, sql: &'static str) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(sql).fetch_one(&self.env.db.pool).await?)
    }

    /// The job waits for space: queued for its time, no attempt spent, nothing half done.
    async fn waits(&self, document: bool, message: &str) -> R {
        let (state, attempts, error, seconds): (String, i32, String, f64) = sqlx::query_as(
            "select state, attempts, last_error, extract(epoch from run_after - now())::float8 from job where id = $1",
        )
        .bind(self.job)
        .fetch_one(&self.env.db.pool)
        .await?;
        assert_eq!((state.as_str(), attempts), ("queued", 0), "{error}");
        let planned = storage_wait_seconds(self.job);
        assert!(seconds <= planned && seconds > planned - 60.0, "{seconds}");
        // the storage, no path, no name and no size
        assert_eq!(
            error,
            format!(
                "StorageFullError: not enough free space for {message}. \
                 The job runs again by itself and finishes once there is space"
            )
        );
        let folder = self.env.dir.path().display().to_string();
        for private in [FILENAME, folder.as_str(), self.sha.as_str()] {
            assert!(!error.contains(private), "{error}");
        }
        assert_eq!(self.leftovers()?, Vec::<String>::new());
        assert_eq!(self.count("select count(*) from document").await?, i64::from(document));
        assert_eq!(self.count("select count(*) from wearable_sample").await?, 0);
        assert_eq!(
            self.count("select count(*) from review_item where kind = 'job_failed'")
                .await?,
            0
        );
        let alex = BlobOwner::Profile(self.fam.profile("alex"));
        assert!(self.env.blobs.exists(alex, &self.sha), "the uploaded file is gone");
        Ok(())
    }

    fn leftovers(&self) -> anyhow::Result<Vec<String>> {
        let names = std::fs::read_dir(self.env.dir.path().join("blobs/tmp"))?
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<_>>()?;
        Ok(names)
    }

    /// The hour is over.
    async fn due(&self) -> R {
        sqlx::query("update job set run_after = now() where id = $1")
            .bind(self.job)
            .execute(&self.env.db.pool)
            .await?;
        Ok(())
    }

    /// One finished import: one export, its two recordings, every sample once, and no second run.
    async fn one_result(&self, blobs: BlobStore) -> R {
        let (state, attempts, error, result): (String, i32, Option<String>, Value) =
            sqlx::query_as("select state, attempts, last_error, result from job where id = $1")
                .bind(self.job)
                .fetch_one(&self.env.db.pool)
                .await?;
        assert_eq!((state.as_str(), attempts, error), ("done", 1, None));
        assert_eq!(
            self.count("select count(*) from document where mime = 'application/zip'")
                .await?,
            1
        );
        assert_eq!(
            self.count("select count(*) from document where doc_type = 'ecg'")
                .await?,
            2
        );
        let samples = self.count("select count(*) from wearable_sample").await?;
        assert!(samples > 10_000, "{samples}");
        assert_eq!(result["accepted"], json!(samples));
        assert_eq!(
            self.count("select count(*) from review_item where kind = 'job_failed'")
                .await?,
            0
        );
        assert_eq!(self.leftovers()?, Vec::<String>::new());
        assert!(!self.run(blobs).await?, "the import ran twice");
        Ok(())
    }
}

/// Whether a spool in the store's tmp folder holds a first batch.
fn spooled(tmp: &Path) -> bool {
    std::fs::read_dir(tmp).is_ok_and(|files| {
        files
            .flatten()
            .any(|f| f.file_name().to_string_lossy().starts_with("copy-ah-") && f.metadata().is_ok_and(|m| m.len() > 0))
    })
}

/// Whether the store's tmp folder holds a copy or a spool of an import, empty or not.
fn started(tmp: &Path) -> bool {
    std::fs::read_dir(tmp).is_ok_and(|files| {
        files
            .flatten()
            .any(|f| f.file_name().to_string_lossy().starts_with("copy-"))
    })
}

#[tokio::test]
async fn an_import_without_space_waits_before_it_starts_and_then_gives_one_result() -> R {
    for document in [false, true] {
        let case = Case::new(Env::new().await?, document).await?;
        // it is still the same wait an hour later, and no attempt is spent
        for _ in 0..2 {
            let tmp = case.env.dir.path().join("blobs/tmp");
            let wrote = Arc::new(AtomicBool::new(false));
            let seen = wrote.clone();
            let low = case.env.blobs.clone().with_spaces(move || {
                seen.fetch_or(started(&tmp), Ordering::Relaxed);
                spaces(32 * MB, 32 * MB, true)
            });
            assert!(case.run(low).await?);
            assert!(!wrote.load(Ordering::Relaxed), "the import wrote before the check");
            case.waits(document, "document storage").await?;
            case.due().await?;
        }
        assert!(case.run(case.env.blobs.clone()).await?);
        case.one_result(case.env.blobs.clone()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn space_that_goes_in_the_middle_leaves_nothing_and_the_retry_gives_one_result() -> R {
    for document in [false, true] {
        let case = Case::new(Env::new().await?, document).await?;
        let tmp = case.env.dir.path().join("blobs/tmp");
        let hit = Arc::new(AtomicBool::new(false));
        let seen = hit.clone();
        let shrinking = case.env.blobs.clone().with_spaces(move || {
            let free = if spooled(&tmp) {
                seen.store(true, Ordering::Relaxed);
                MB
            } else {
                PLENTY
            };
            spaces(free, free, true)
        });
        assert!(case.run(shrinking).await?);
        assert!(hit.load(Ordering::Relaxed), "the space ended before the first batch");
        case.waits(document, "document storage").await?;
        case.due().await?;
        assert!(case.run(case.env.blobs.clone()).await?);
        case.one_result(case.env.blobs.clone()).await?;
    }
    Ok(())
}

/// Each volume is checked before a first run, and named by what it holds.
#[tokio::test]
async fn separate_volumes_are_named_by_what_they_hold() -> R {
    for (temporary, documents, name) in [
        (32 * MB, PLENTY, "temporary files"),
        (PLENTY, 32 * MB, "document storage"),
    ] {
        let case = Case::new(Env::new().await?, false).await?;
        let blobs = case.env.blobs.clone();
        let low = blobs.clone().with_spaces(move || spaces(temporary, documents, false));
        assert!(case.run(low).await?);
        case.waits(false, name).await?;
        case.due().await?;
        let enough = blobs.with_spaces(|| spaces(PLENTY, PLENTY, false));
        assert!(case.run(enough.clone()).await?);
        case.one_result(enough).await?;
    }
    Ok(())
}

/// PostgreSQL's disk is another volume. It says so itself, before the first row or among the samples.
#[tokio::test]
async fn a_full_database_disk_waits_too() -> R {
    for document in [false, true] {
        let case = Case::new(Env::new().await?, document).await?;
        sqlx::raw_sql(
            "create function no_space() returns trigger language plpgsql as $$ begin \
         raise exception 'could not extend file' using errcode = 'disk_full'; end $$",
        )
        .execute(&case.env.db.pool)
        .await?;
        for (create, drop) in [
            (
                "create trigger no_space before insert on document for each row execute function no_space()",
                "drop trigger no_space on document",
            ),
            (
                "create trigger no_space before insert on wearable_sample for each row execute function no_space()",
                "drop trigger no_space on wearable_sample",
            ),
        ] {
            sqlx::raw_sql(create).execute(&case.env.db.pool).await?;
            assert!(case.run(case.env.blobs.clone()).await?);
            case.waits(document, "the database").await?;
            sqlx::raw_sql(drop).execute(&case.env.db.pool).await?;
            case.due().await?;
        }
        assert!(case.run(case.env.blobs.clone()).await?);
        case.one_result(case.env.blobs.clone()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_import_with_enough_space_runs_at_once() -> R {
    let case = Case::new(Env::new().await?, false).await?;
    assert!(case.run(case.env.blobs.clone()).await?);
    case.one_result(case.env.blobs.clone()).await
}

/// The import of a stored document needs the one connection its transaction holds, and no second one.
#[tokio::test]
async fn a_stored_export_imports_on_a_single_connection() -> R {
    let case = Case::new(Env::new().await?, true).await?;
    let mut ctx = case.context(case.env.blobs.clone())?;
    ctx.pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect(&case.env.db.url)
        .await?;
    let ran = run_one(&ctx, "core", Some(&[KIND.into()])).await?;
    assert_eq!(ran.map(|j| j.id), Some(case.job));
    ctx.pool.close().await;
    case.one_result(case.env.blobs.clone()).await
}

/// The same on a real disk of 48 MB: the check sees a file that takes the space, and a write that the
/// check let through (it is told that there is plenty) fails as the kernel makes it fail.
#[tokio::test]
#[ignore = "needs a small disk of its own: scripts/small-disk.sh"]
async fn a_disk_that_really_fills_up() -> R {
    let small = std::env::var("OWNHEALTH_SMALL_DISK").expect("run it through scripts/small-disk.sh");
    let Env { db, .. } = Env::new().await?;
    let dir = tempfile::tempdir_in(&small)?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let total = blobs.spaces()?.temporary.free;
    assert!(total < 64 * MB, "not a small disk: {total} bytes free");
    let case = Case::new(Env { db, dir, blobs }, false).await?;

    let filler = Path::new(&small).join("filler");
    let fill = |leave: u64| -> anyhow::Result<()> {
        let free = case.env.blobs.spaces()?.temporary.free;
        std::fs::write(&filler, vec![0u8; free.saturating_sub(leave) as usize])?;
        Ok(())
    };
    fill(16 * MB)?;
    assert!(case.run(case.env.blobs.clone()).await?);
    case.waits(false, "document storage").await?;
    std::fs::remove_file(&filler)?;
    case.due().await?;

    // room for the copy of the zip, and not for the spools after it
    let zip = case
        .env
        .blobs
        .size(BlobOwner::Profile(case.fam.profile("alex")), &case.sha)?;
    fill(zip + 256 * 1024)?;
    let blind = case.env.blobs.clone().with_spaces(|| spaces(PLENTY, PLENTY, true));
    assert!(case.run(blind).await?);
    case.waits(false, "document storage").await?;
    std::fs::remove_file(&filler)?;
    case.due().await?;

    assert!(case.run(case.env.blobs.clone()).await?);
    case.one_result(case.env.blobs.clone()).await
}
