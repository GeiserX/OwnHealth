//! A queued import holds the file its payload names, for every removal: the moved-document cleanup
//! (`household::drop_moved_copies`) and the upload removal (`blobs::remove_unheld_upload`) read the
//! same holders (`blobs::holders`), which see a live job's `blob_sha256` and the values of its `files`
//! object (a genome upload's attached VCF and index). Synthetic bytes only.

use anyhow::Result;
use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::documents::Moved;
use ownhealth_core::jobs::{EnqueueOptions, enqueue};
use ownhealth_core::testing::TestDb;
use serde_json::json;

/// 32 bytes of 'L', base64: a test key, never a real one. With it the store seals each profile's copy.
const TEST_SECRETS_KEY: &str = "TExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTEw=";

struct Fixture {
    db: TestDb,
    _dir: tempfile::TempDir,
    blobs: BlobStore,
    family: Family,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let db = TestDb::new().await?;
        let dir = tempfile::tempdir()?;
        let mut settings = db.settings(dir.path())?;
        settings.secrets_key = Some(TEST_SECRETS_KEY.into());
        let blobs = BlobStore::for_settings(&settings)?;
        let mut conn = db.pool.acquire().await?;
        let family = create_rivera_family(&mut conn, "Rivera").await?;
        Ok(Self {
            db,
            _dir: dir,
            blobs,
            family,
        })
    }

    /// Store `data` for `profile` and commit, as an upload does before it queues its importer.
    async fn store(&self, profile: uuid::Uuid, data: &[u8]) -> Result<String> {
        let mut tx = self.db.pool.begin().await?;
        let (sha, _) =
            ownhealth_core::arrive::store_bytes(&mut tx, &self.blobs, BlobOwner::Profile(profile), data.to_vec())
                .await?;
        tx.commit().await?;
        Ok(sha)
    }

    async fn queue(&self, kind: &str, payload: serde_json::Value) -> Result<()> {
        let mut conn = self.db.pool.acquire().await?;
        enqueue(&mut conn, kind, &payload, EnqueueOptions::default()).await?;
        Ok(())
    }
}

#[tokio::test]
async fn a_moved_document_s_cleanup_keeps_the_file_of_a_queued_import() -> Result<()> {
    let f = Fixture::new().await?;
    let alex = f.family.profile("alex");
    let sha = f
        .store(alex, b"{\"resourceType\": \"Bundle\", \"id\": \"rivera-labnorte\"}")
        .await?;
    // Alex uploads the same bundle again: its import is queued, and no row names the file yet.
    f.queue(
        "import.fhir_bundle",
        json!({"profile_id": alex.to_string(), "household_id": f.family.household_id.to_string(), "blob_sha256": sha}),
    )
    .await?;
    // The cleanup of a document that moved off Alex with the same bytes runs now.
    let mut conn = f.db.pool.acquire().await?;
    let moved = Moved {
        from: BlobOwner::Profile(alex),
        shas: vec![sha.clone()],
    };
    ownhealth_auth::household::drop_moved_copies(&mut conn, &f.blobs, moved).await?;
    assert!(
        f.blobs.exists(BlobOwner::Profile(alex), &sha),
        "the cleanup removed the file of Alex's queued import"
    );
    Ok(())
}

#[tokio::test]
async fn an_upload_removal_keeps_the_index_a_queued_genome_import_names() -> Result<()> {
    let f = Fixture::new().await?;
    let alex = f.family.profile("alex");
    let index = f.store(alex, b"TBI\x01 synthetic index of Alex Rivera's calls").await?;
    // The genome import names its attached index in `files`, not in `blob_sha256`.
    f.queue(
        "import.genome_facts",
        json!({
            "profile_id": alex.to_string(),
            "household_id": f.family.household_id.to_string(),
            "blob_sha256": "ab".repeat(32),
            "files": {"alex.vcf.gz.tbi": index},
        }),
    )
    .await?;
    let mut tx = f.db.pool.begin().await?;
    let _ = ownhealth_core::blobs::remove_unheld_upload(&mut tx, &f.blobs, alex, &index).await?;
    tx.commit().await?;
    assert!(
        f.blobs.exists(BlobOwner::Profile(alex), &index),
        "the removal deleted the index a queued genome import reads"
    );
    Ok(())
}

/// The cleanup of a moved document that finds nobody holding the bytes while another transaction claims
/// their plain copy runs again for it, and its job says that, not that a backup is copying the files.
#[tokio::test]
async fn a_moved_documents_cleanup_that_finds_the_plain_copy_claimed_says_so() -> Result<()> {
    use ownhealth_core::documents::DROP_MOVED_JOB;
    use ownhealth_core::jobs::{JobContext, run_one};
    use ownhealth_core::lock_set::{BlobMode, LockSet};
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let settings = db.settings(dir.path())?;
    // a store that does not seal: every owner reads one plain copy
    let blobs = BlobStore::new(dir.path())?;
    let mut conn = db.pool.acquire().await?;
    let family = create_rivera_family(&mut conn, "Rivera").await?;
    let alex = family.profile("alex");
    let sha = blobs.put_bytes(
        BlobOwner::Profile(alex),
        b"%PDF-1.4 LabNorte lipid panel, moved off Alex Rivera",
    )?;
    ownhealth_auth::household::register();
    let ctx = JobContext::new(db.pool.clone(), settings.into(), blobs.clone());
    enqueue(
        &mut conn,
        DROP_MOVED_JOB,
        &json!({"profile_id": alex.to_string(), "blobs": [sha]}),
        EnqueueOptions::default(),
    )
    .await?;
    // a writer of the same bytes holds the plain copy's claim while the cleanup runs
    let mut writer = db.pool.begin().await?;
    LockSet::new()
        .plain(&sha, BlobMode::Shared)
        .acquire_unplanned(&mut writer)
        .await?;
    let ran = run_one(&ctx, "core", Some(&[DROP_MOVED_JOB.to_string()])).await?;
    writer.rollback().await?;
    anyhow::ensure!(ran.is_some(), "the cleanup did not run");
    let error: Option<String> = sqlx::query_scalar("select last_error from job where kind = $1")
        .bind(DROP_MOVED_JOB)
        .fetch_one(&db.pool)
        .await?;
    let error = error.unwrap_or_default();
    assert!(
        error.contains("plain copy") && !error.contains("backup"),
        "the job's error names the wrong reason: {error}"
    );
    assert!(blobs.has_plain(&sha)?, "the claimed plain copy went");
    Ok(())
}
