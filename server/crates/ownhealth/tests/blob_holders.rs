//! A queued import holds the file its payload names, for every removal: the moved-document cleanup
//! (`household::drop_moved_copies`) and the upload removal (`blobs::remove_unheld_upload`) read the
//! same holders (`blobs::holders`), which see a live job's `blob_sha256` and the values of its `files`
//! object (a genome upload's attached VCF and index). Synthetic bytes only.

use anyhow::Result;
use ownhealth_core::blobs::{BlobOwner, BlobStore, Removed};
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
    settings: ownhealth_core::config::Settings,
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
            settings,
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
    let removed = ownhealth_core::blobs::remove_unheld_upload(&mut tx, &f.blobs, alex, &index).await?;
    tx.commit().await?;
    assert_eq!(
        removed,
        Removed::Done(false),
        "the removal did not read the holders to its end"
    );
    assert!(
        f.blobs.exists(BlobOwner::Profile(alex), &index),
        "the removal deleted the index a queued genome import reads"
    );
    // Once the import is over, nothing holds the index: the same removal takes it.
    sqlx::query("update job set state = 'done', finished_at = now() where kind = 'import.genome_facts'")
        .execute(&f.db.pool)
        .await?;
    let mut tx = f.db.pool.begin().await?;
    let removed = ownhealth_core::blobs::remove_unheld_upload(&mut tx, &f.blobs, alex, &index).await?;
    tx.commit().await?;
    assert_eq!(removed, Removed::Done(true), "the removal kept a file nobody holds");
    assert!(!f.blobs.exists(BlobOwner::Profile(alex), &index));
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
    let (error, state, attempts): (Option<String>, String, i32) =
        sqlx::query_as("select last_error, state, attempts from job where kind = $1")
            .bind(DROP_MOVED_JOB)
            .fetch_one(&db.pool)
            .await?;
    let error = error.unwrap_or_default();
    assert!(
        error.contains("plain copy") && !error.contains("backup"),
        "the job's error names the wrong reason: {error}"
    );
    // a wait, not a failure: the job is queued again and its attempt is given back
    assert_eq!((state.as_str(), attempts), ("queued", 0), "the wait spent an attempt");
    assert!(blobs.has_plain(&sha)?, "the claimed plain copy went");
    // the claim is gone: once the job is due again, it removes the plain copy
    sqlx::query("update job set run_after = now() where kind = $1")
        .bind(DROP_MOVED_JOB)
        .execute(&db.pool)
        .await?;
    let ran = run_one(&ctx, "core", Some(&[DROP_MOVED_JOB.to_string()])).await?;
    anyhow::ensure!(ran.is_some(), "the cleanup did not run again");
    let state: String = sqlx::query_scalar("select state from job where kind = $1")
        .bind(DROP_MOVED_JOB)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(state, "done");
    assert!(!blobs.has_plain(&sha)?, "the plain copy stayed after its claim ended");
    Ok(())
}

/// Run the due hold and removal jobs on the core queue, as the worker does.
async fn run_removals(f: &Fixture) -> Result<usize> {
    use ownhealth_core::blobs::{HOLD_JOB, REMOVE_UPLOAD_JOB};
    use ownhealth_core::jobs::{JobContext, run_one};
    ownhealth_auth::household::register();
    let ctx = JobContext::new(f.db.pool.clone(), f.settings.clone().into(), f.blobs.clone());
    let kinds = [HOLD_JOB.to_string(), REMOVE_UPLOAD_JOB.to_string()];
    let mut ran = 0;
    while run_one(&ctx, "core", Some(&kinds)).await?.is_some() {
        ran += 1;
    }
    Ok(ran)
}

/// Make every queued hold of the test due now, as its time coming would.
async fn holds_end(f: &Fixture, sha: &str) -> Result<()> {
    sqlx::query(
        "update job set run_after = now() where kind = $1 and state = 'queued' and payload->>'blob_sha256' = $2",
    )
    .bind(ownhealth_core::blobs::HOLD_JOB)
    .bind(sha)
    .execute(&f.db.pool)
    .await?;
    Ok(())
}

/// A request's files land under a hold committed before they land. A request that never commits (an
/// error, a rollback, a caller gone while the files land) leaves the hold, which removes the file at its
/// time: nothing is left on disk that no row names and no job will remove. One that commits ends the
/// hold in the same transaction, and its rows keep the file.
#[tokio::test]
async fn a_landing_that_never_commits_leaves_its_hold_which_removes_the_file() -> Result<()> {
    use ownhealth_core::blobs::{ClaimMode, claim_writes, hold_request_files, land_held};
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let owner = BlobOwner::Profile(alex);
    for commits in [false, true] {
        let bytes = format!("%PDF-1.4 synthetic LabNorte report, committed: {commits}");
        let staged = f.blobs.stage(owner, bytes.as_bytes())?;
        let sha = staged.sha256().to_string();
        let mut conn = f.db.pool.acquire().await?;
        let hold = hold_request_files(&mut conn, hh, alex, &[sha.as_str()]).await?;
        let mut tx = f.db.pool.begin().await?;
        let claim = claim_writes(&mut tx, &[(owner, sha.as_str())], ClaimMode::Write).await?;
        land_held(&mut tx, claim, &hold, vec![staged]).await?;
        if commits {
            // the request's row: its import, which names the file
            enqueue(
                &mut tx,
                "import.fhir_bundle",
                &json!({"profile_id": alex.to_string(), "household_id": hh.to_string(), "blob_sha256": sha}),
                EnqueueOptions::default(),
            )
            .await?;
            tx.commit().await?;
        } else {
            // the request ends without a commit, as a dropped request's transaction does
            tx.rollback().await?;
        }
        assert!(f.blobs.exists(owner, &sha), "committed: {commits}");
        let queued: i64 = sqlx::query_scalar(
            "select count(*) from job where kind = $1 and state = 'queued' and payload->>'blob_sha256' = $2",
        )
        .bind(ownhealth_core::blobs::HOLD_JOB)
        .bind(&sha)
        .fetch_one(&f.db.pool)
        .await?;
        assert_eq!(queued, i64::from(!commits), "committed: {commits}: the hold");
        holds_end(&f, &sha).await?;
        run_removals(&f).await?;
        assert_eq!(
            f.blobs.exists(owner, &sha),
            commits,
            "committed: {commits}: the file after the hold's time"
        );
    }
    Ok(())
}

/// Each hold keeps its file for its own time: a removal request that runs meanwhile keeps the file, and
/// a later hold of the same file (the same link received again) keeps it after the first one ends. Once
/// no hold is left, the file goes.
#[tokio::test]
async fn a_file_stays_until_its_last_hold_ends() -> Result<()> {
    use ownhealth_core::blobs::{hold_files, queue_removal};
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let owner = BlobOwner::Profile(alex);
    let sha = f
        .blobs
        .put_bytes(owner, b"synthetic encrypted file of a received link")?;
    let mut conn = f.db.pool.acquire().await?;
    let soon = chrono::Utc::now() + chrono::Duration::hours(1);
    let _first = hold_files(&mut conn, hh, alex, &[sha.as_str()], soon).await?;
    let _second = hold_files(&mut conn, hh, alex, &[sha.as_str()], soon + chrono::Duration::hours(23)).await?;
    // an ordinary removal request, due now
    queue_removal(&mut conn, hh, alex, &sha).await?;
    assert_eq!(run_removals(&f).await?, 1);
    assert!(f.blobs.exists(owner, &sha), "a removal request cut a hold short");
    // the first hold's time comes: the second still keeps the file
    sqlx::query("update job set run_after = now() where kind = $1 and run_after < $2 and state = 'queued'")
        .bind(ownhealth_core::blobs::HOLD_JOB)
        .bind(soon + chrono::Duration::minutes(1))
        .execute(&f.db.pool)
        .await?;
    assert_eq!(run_removals(&f).await?, 1);
    assert!(
        f.blobs.exists(owner, &sha),
        "the end of the first hold removed a file the second holds"
    );
    holds_end(&f, &sha).await?;
    assert_eq!(run_removals(&f).await?, 1);
    assert!(!f.blobs.exists(owner, &sha), "the file stayed after its last hold");
    Ok(())
}

/// A removal request folds into the queued removal of the same file, and once that job has freed its key
/// (as it does under its claim, before it reads the holders) the next request is a job of its own.
#[tokio::test]
async fn a_removal_request_folds_or_queues_a_job_of_its_own() -> Result<()> {
    use ownhealth_core::blobs::{REMOVE_UPLOAD_JOB, queue_removal};
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let sha = "cd".repeat(32);
    let mut conn = f.db.pool.acquire().await?;
    let count = "select count(*) from job where kind = 'blobs.remove_upload'";
    assert_eq!(REMOVE_UPLOAD_JOB, "blobs.remove_upload");
    queue_removal(&mut conn, hh, alex, &sha).await?;
    queue_removal(&mut conn, hh, alex, &sha).await?;
    let jobs: i64 = sqlx::query_scalar(count).fetch_one(&mut *conn).await?;
    assert_eq!(jobs, 1, "a second request did not fold");
    sqlx::query("update job set dedupe_key = null where kind = $1")
        .bind(REMOVE_UPLOAD_JOB)
        .execute(&mut *conn)
        .await?;
    queue_removal(&mut conn, hh, alex, &sha).await?;
    let jobs: i64 = sqlx::query_scalar(count).fetch_one(&mut *conn).await?;
    assert_eq!(jobs, 2, "a request after the key was freed was lost");
    Ok(())
}
