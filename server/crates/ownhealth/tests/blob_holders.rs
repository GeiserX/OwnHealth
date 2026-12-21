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
        let (_dir, spool, sha) = spool(bytes.as_bytes())?;
        let mut conn = f.db.pool.acquire().await?;
        let hold = hold_request_files(&mut conn, hh, alex, &[sha.as_str()]).await?;
        let mut tx = f.db.pool.begin().await?;
        let claim = claim_writes(&mut tx, &[(owner, sha.as_str())], ClaimMode::Write).await?;
        let landed = land_held(&mut tx, &f.blobs, claim, &hold, &[spool.as_path()]).await?;
        assert!(landed.is_some(), "a waiting hold refused its landing");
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

/// A spooled request file with `bytes`, as a route keeps it before it lands, and its sha256.
fn spool(bytes: &[u8]) -> Result<(tempfile::TempDir, std::path::PathBuf, String)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("upload");
    std::fs::write(&path, bytes)?;
    let sha = ownhealth_core::blobs::sha256_file(&path)?;
    Ok((dir, path, sha))
}

/// The state and retry error of the holds of `sha`.
async fn hold_rows(f: &Fixture, sha: &str) -> Result<Vec<(String, Option<String>)>> {
    Ok(
        sqlx::query_as(
            "select state, last_error from job where kind = $1 and payload->>'blob_sha256' = $2 order by id",
        )
        .bind(ownhealth_core::blobs::HOLD_JOB)
        .bind(sha)
        .fetch_all(&f.db.pool)
        .await?,
    )
}

/// A hold whose time came before its files landed (the worker ran it while the request waited for a
/// lock) covers nothing any more: its job removed, or is removing, what no row names. The landing
/// refuses it and publishes nothing, so the request holds its files again; a hold still waiting lets
/// them land.
#[tokio::test]
async fn a_landing_refuses_a_hold_whose_time_already_came() -> Result<()> {
    use ownhealth_core::blobs::{ClaimMode, claim_writes, hold_request_files, land_held};
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let owner = BlobOwner::Profile(alex);
    let (_dir, spool, sha) = spool(b"%PDF-1.4 synthetic report of a slow request")?;
    let mut conn = f.db.pool.acquire().await?;
    let hold = hold_request_files(&mut conn, hh, alex, &[sha.as_str()]).await?;
    // the request waits on a lock past the hold's time, and the worker runs the hold meanwhile
    holds_end(&f, &sha).await?;
    assert_eq!(run_removals(&f).await?, 1);
    let mut tx = f.db.pool.begin().await?;
    let claim = claim_writes(&mut tx, &[(owner, sha.as_str())], ClaimMode::Write).await?;
    let landed = land_held(&mut tx, &f.blobs, claim, &hold, &[spool.as_path()]).await?;
    assert_eq!(landed, None, "the landing took a hold whose job had already run");
    tx.rollback().await?;
    assert!(
        !f.blobs.exists(owner, &sha),
        "a file landed under a hold that no longer runs"
    );
    // a fresh hold, as the request takes on its next try, lets it land
    let hold = hold_request_files(&mut conn, hh, alex, &[sha.as_str()]).await?;
    let mut tx = f.db.pool.begin().await?;
    let claim = claim_writes(&mut tx, &[(owner, sha.as_str())], ClaimMode::Write).await?;
    assert!(
        land_held(&mut tx, &f.blobs, claim, &hold, &[spool.as_path()])
            .await?
            .is_some()
    );
    tx.rollback().await?;
    assert!(f.blobs.exists(owner, &sha));
    holds_end(&f, &sha).await?;
    run_removals(&f).await?;
    assert!(
        !f.blobs.exists(owner, &sha),
        "the fresh hold did not remove the file it kept"
    );
    Ok(())
}

/// A request dropped while its files land takes the landing with it: no file is published after its
/// transaction ended, so the hold, which cannot run while that transaction holds it, removes every file
/// the landing published. The spool is a pipe here, so the landing waits for its bytes while the request
/// is dropped and its hold falls due.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_landing_dropped_midway_publishes_nothing_its_hold_does_not_remove() -> Result<()> {
    use ownhealth_core::blobs::{ClaimMode, claim_writes, hold_files, land_held};
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let owner = BlobOwner::Profile(alex);
    let bytes = b"%PDF-1.4 synthetic report of a request that is dropped".to_vec();
    let (dir, _plain, sha) = spool(&bytes)?;
    let pipe = dir.path().join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status()?;
    anyhow::ensure!(made.success(), "mkfifo failed");
    let mut conn = f.db.pool.acquire().await?;
    // a hold whose time has already come: only the landing's lock keeps its job from running
    let hold = hold_files(&mut conn, hh, alex, &[sha.as_str()], chrono::Utc::now()).await?;
    let hold_id: i64 =
        sqlx::query_scalar("select id from job where kind = $1 and state = 'queued' and payload->>'blob_sha256' = $2")
            .bind(ownhealth_core::blobs::HOLD_JOB)
            .bind(&sha)
            .fetch_one(&f.db.pool)
            .await?;
    let (pool, blobs, source, held) = (f.db.pool.clone(), f.blobs.clone(), pipe.clone(), sha.clone());
    let mut landing = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        let claim = claim_writes(&mut tx, &[(owner, held.as_str())], ClaimMode::Write).await?;
        let landed = land_held(&mut tx, &blobs, claim, &hold, &[source.as_path()]).await?;
        tx.commit().await?;
        anyhow::Ok(landed)
    });
    // Retry O_WRONLY|O_NONBLOCK on a helper thread: POSIX returns ENXIO until landing opens the
    // read end, giving an explicit handshake that landing reached File::open while staying
    // cancellable and bounded if landing fails early.
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer_cancel = cancel.clone();
    let (opened_tx, opened_rx) = tokio::sync::oneshot::channel::<Result<()>>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Result<()>>();
    let writer_pipe = pipe.clone();
    let writer = std::thread::spawn(move || {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::atomic::Ordering;
        let res = (|| -> Result<()> {
            let mut f = loop {
                if writer_cancel.load(Ordering::Acquire) {
                    return Ok(());
                }
                match std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&writer_pipe)
                {
                    Ok(f) => {
                        let _ = opened_tx.send(Ok(()));
                        break f;
                    }
                    Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(e) => {
                        let _ = opened_tx.send(Err(e.into()));
                        return Ok(());
                    }
                }
            };
            if go_rx.recv().is_ok() {
                let mut written = 0;
                while written < bytes.len() {
                    if writer_cancel.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    match f.write(&bytes[written..]) {
                        Ok(0) => anyhow::bail!("short write to FIFO"),
                        Ok(n) => written += n,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                f.flush()?;
            }
            Ok(())
        })();
        let _ = done_tx.send(res);
    });
    let handshake = tokio::select! {
        res = tokio::time::timeout(std::time::Duration::from_secs(20), opened_rx) => {
            match res {
                Ok(Ok(Ok(()))) => Ok(()),
                Ok(Ok(Err(e))) => Err(anyhow::anyhow!("FIFO writer open failed: {e:#}")),
                Ok(Err(_)) => Err(anyhow::anyhow!("FIFO writer exited before handshake")),
                Err(_) => Err(anyhow::anyhow!("timed out waiting for landing to open the FIFO")),
            }
        }
        res = &mut landing => {
            match res {
                Ok(Ok(_)) => Err(anyhow::anyhow!("landing finished before opening the FIFO")),
                Ok(Err(e)) => Err(anyhow::anyhow!("landing failed before opening the FIFO: {e:#}")),
                Err(e) => Err(anyhow::anyhow!("landing panicked before opening the FIFO: {e}")),
            }
        }
    };
    if let Err(e) = handshake {
        cancel.store(true, std::sync::atomic::Ordering::Release);
        drop(go_tx);
        landing.abort();
        let _ = writer.join();
        // abort cannot interrupt a landing already blocked in its synchronous File::open of the
        // FIFO (it may have got there just before the deadline): open and close the write end until
        // the landing task ends, so that read sees EOF and the runtime can shut down
        let release_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !landing.is_finished() && std::time::Instant::now() < release_deadline {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&pipe);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        return Err(e);
    }
    anyhow::ensure!(
        hold_is_locked(&f, hold_id).await?,
        "landing opened the FIFO without holding its hold row"
    );
    // the caller goes away; a landing that outlives it would let its transaction end, and the hold go,
    // while it still waits for the bytes
    landing.abort();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while hold_is_locked(&f, hold_id).await? && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // the worker comes for the due hold while the landing still waits
    let ran_while_landing = run_removals(&f).await?;
    assert_eq!(
        ran_while_landing, 0,
        "removal worker processed hold row {hold_id} while landing was still in flight"
    );
    // Release the FIFO writer now that the hold probe has run.
    let _ = go_tx.send(());
    let writer_res = match tokio::time::timeout(std::time::Duration::from_secs(10), done_rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err(anyhow::anyhow!("the pipe writer exited without reporting")),
        Err(_) => {
            cancel.store(true, std::sync::atomic::Ordering::Release);
            let _ = writer.join();
            anyhow::bail!("timed out waiting for the pipe writer to finish");
        }
    };
    writer.join().map_err(|_| anyhow::anyhow!("the pipe writer panicked"))?;
    writer_res?;
    match tokio::time::timeout(std::time::Duration::from_secs(10), &mut landing).await {
        Ok(Err(join_err)) if join_err.is_cancelled() => {}
        Ok(Err(join_err)) => anyhow::bail!("landing panicked instead of cancelling: {join_err}"),
        Ok(Ok(Ok(_))) => anyhow::bail!("landing completed instead of being cancelled"),
        Ok(Ok(Err(e))) => anyhow::bail!("landing failed unexpectedly before abort: {e:#}"),
        Err(_) => anyhow::bail!("timed out waiting for aborted landing to exit"),
    }
    let state_before_cleanup: Option<String> = sqlx::query_scalar("select state from job where id = $1")
        .bind(hold_id)
        .fetch_optional(&f.db.pool)
        .await?;
    assert_eq!(
        state_before_cleanup.as_deref(),
        Some("queued"),
        "expected hold row {hold_id} to stay queued before cleanup"
    );
    // Wait for the aborted landing's rolled-back transaction to release its lock on the hold row,
    // then run the removal worker to clean up the staged file.
    let unlock_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while hold_is_locked(&f, hold_id).await? {
        anyhow::ensure!(
            std::time::Instant::now() < unlock_deadline,
            "aborted landing did not release its lock on hold row {hold_id} within 30s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let ran_after = run_removals(&f).await?;
    let state_after_cleanup: Option<String> = sqlx::query_scalar("select state from job where id = $1")
        .bind(hold_id)
        .fetch_optional(&f.db.pool)
        .await?;
    assert_eq!(
        state_after_cleanup.as_deref(),
        Some("done"),
        "expected hold row {hold_id} to reach done through the removal worker (ran_after={ran_after})"
    );
    assert!(
        ran_after >= 1,
        "expected the removal worker to process hold row {hold_id}"
    );
    assert!(
        !f.blobs.exists(owner, &sha),
        "a dropped landing published a file after its hold ran ({ran_while_landing} holds ran while it \
         landed, {ran_after} after)"
    );
    Ok(())
}

/// Whether the queued hold row `hold_id` exists in `queued` state and is held by another
/// transaction (an absent or non-queued row does not count as held).
async fn hold_is_locked(f: &Fixture, hold_id: i64) -> Result<bool> {
    let mut probe = f.db.pool.begin().await?;
    let state: Option<String> = sqlx::query_scalar("select state from job where id = $1")
        .bind(hold_id)
        .fetch_optional(&mut *probe)
        .await?;
    if state.as_deref() != Some("queued") {
        probe.rollback().await?;
        return Ok(false);
    }
    let free: Option<i64> =
        sqlx::query_scalar("select id from job where id = $1 and state = 'queued' for update skip locked")
            .bind(hold_id)
            .fetch_optional(&mut *probe)
            .await?;
    probe.rollback().await?;
    Ok(free.is_none())
}

/// A hold that met a backup on its way (a wait, with a retry error) and is then ended by the request
/// that commits its files ends as a finished job does: done, without the error.
#[tokio::test]
async fn a_released_hold_ends_without_its_retry_error() -> Result<()> {
    use ownhealth_core::blobs::{ClaimMode, claim_writes, hold_request_files, land_held};
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let owner = BlobOwner::Profile(alex);
    let (_dir, spool, sha) = spool(b"%PDF-1.4 synthetic report filed during a backup")?;
    let mut conn = f.db.pool.acquire().await?;
    let hold = hold_request_files(&mut conn, hh, alex, &[sha.as_str()]).await?;
    sqlx::query("update job set last_error = 'BlobBusy: a backup copies the files' where kind = $1 and payload->>'blob_sha256' = $2")
        .bind(ownhealth_core::blobs::HOLD_JOB)
        .bind(&sha)
        .execute(&f.db.pool)
        .await?;
    let mut tx = f.db.pool.begin().await?;
    let claim = claim_writes(&mut tx, &[(owner, sha.as_str())], ClaimMode::Write).await?;
    assert!(
        land_held(&mut tx, &f.blobs, claim, &hold, &[spool.as_path()])
            .await?
            .is_some()
    );
    tx.commit().await?;
    assert_eq!(hold_rows(&f, &sha).await?, vec![("done".to_string(), None)]);
    Ok(())
}

/// A job that named a file and died before a row of its own named it lets the file go: a removal that
/// skipped the file while the job waited (a profile deletion) does not come back, so the job's end
/// queues the file's removal. A file a row names stays.
#[tokio::test]
async fn a_dead_job_queues_the_removal_of_the_files_it_held() -> Result<()> {
    use ownhealth_core::jobs::{JobContext, JobError, register_handler, run_one};
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let owner = BlobOwner::Profile(alex);
    register_handler("test.dies_holding_a_file", |_ctx, _job| {
        Box::pin(async { Err(JobError::permanent("synthetic bundle that does not parse")) })
    });
    let sha = f.store(alex, b"{\"resourceType\": \"Bundle\"").await?;
    f.queue(
        "test.dies_holding_a_file",
        json!({"profile_id": alex.to_string(), "household_id": hh.to_string(), "blob_sha256": sha}),
    )
    .await?;
    let ctx = JobContext::new(f.db.pool.clone(), f.settings.clone().into(), f.blobs.clone());
    let kinds = ["test.dies_holding_a_file".to_string()];
    let job = run_one(&ctx, "core", Some(&kinds)).await?;
    assert!(job.is_some(), "the job did not run");
    let state: String = sqlx::query_scalar("select state from job where kind = 'test.dies_holding_a_file'")
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(state, "dead");
    assert!(run_removals(&f).await? >= 1, "the dead job queued no removal");
    assert!(
        !f.blobs.exists(owner, &sha),
        "the file of a dead job stayed with nothing to name it"
    );
    Ok(())
}

/// Two requests that queue the removals of the same files, in opposite orders, both commit: the
/// removals are queued in one order (profile, then hash), so the second waits for the first instead of
/// each waiting for the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removals_queued_in_opposite_orders_never_wait_on_each_other() -> Result<()> {
    use ownhealth_core::blobs::{queue_removal, queue_removals};
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let (first, second) = ("1a".repeat(32), "2b".repeat(32));
    let mut one = f.db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '10s'").execute(&mut *one).await?;
    queue_removal(&mut one, hh, alex, &first).await?;
    // the other request lists the second file first
    let (pool, a, b) = (f.db.pool.clone(), first.clone(), second.clone());
    let other = tokio::spawn(async move {
        let mut two = pool.begin().await?;
        sqlx::query("set local lock_timeout = '10s'").execute(&mut *two).await?;
        queue_removals(&mut two, hh, [(alex, b), (alex, a)]).await?;
        two.commit().await?;
        anyhow::Ok(())
    });
    // wait until the other request waits for a lock
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity where wait_event_type = 'Lock' and datname = current_database()",
        )
        .fetch_one(&f.db.pool)
        .await?;
        if waiting > 0 {
            break;
        }
        anyhow::ensure!(std::time::Instant::now() < deadline, "the other request never waited");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    queue_removal(&mut one, hh, alex, &second).await?;
    one.commit().await?;
    other.await??;
    let jobs: i64 = sqlx::query_scalar("select count(*) from job where kind = 'blobs.remove_upload'")
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(jobs, 2);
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

/// Periodic maintenance revives dead holds older than a day across all profiles (even without any
/// Health Auto Export push), while keeping freshly dead holds untouched during an outage.
#[tokio::test]
async fn periodic_maintenance_revives_old_dead_holds_across_profiles() -> Result<()> {
    use ownhealth_core::blobs::{HOLD_JOB, hold_request_files, requeue_dead_upload_removals};
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let owner = BlobOwner::Profile(alex);
    let old_sha = f.blobs.put_bytes(owner, b"synthetic old dead hold file")?;
    let fresh_sha = f.blobs.put_bytes(owner, b"synthetic fresh dead hold file")?;
    let mut conn = f.db.pool.acquire().await?;
    let _h1 = hold_request_files(&mut conn, hh, alex, &[old_sha.as_str()]).await?;
    let _h2 = hold_request_files(&mut conn, hh, alex, &[fresh_sha.as_str()]).await?;
    sqlx::query(
        "update job set state = 'dead', finished_at = now() - interval '2 days' \
         where kind = $1 and payload->>'blob_sha256' = $2",
    )
    .bind(HOLD_JOB)
    .bind(&old_sha)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "update job set state = 'dead', finished_at = now() - interval '1 hour' \
         where kind = $1 and payload->>'blob_sha256' = $2",
    )
    .bind(HOLD_JOB)
    .bind(&fresh_sha)
    .execute(&mut *conn)
    .await?;
    let revived = requeue_dead_upload_removals(&mut conn, None).await?;
    assert_eq!(revived, 1, "only the day-old dead hold should be revived");
    assert_eq!(run_removals(&f).await?, 1);
    assert!(
        !f.blobs.exists(owner, &old_sha),
        "revived dead hold should unlink its file"
    );
    assert!(f.blobs.exists(owner, &fresh_sha), "fresh dead hold must wait its day");
    Ok(())
}

/// Reaping expired jobs that each hold different files never retains removal locks across jobs: a
/// concurrent transaction queuing removals in canonical (X, Y) order never deadlocks against a reaper
/// that sees an expired job holding Y before one holding X.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reaping_expired_jobs_does_not_hold_removal_locks_across_jobs() -> Result<()> {
    use ownhealth_core::blobs::{REMOVE_UPLOAD_JOB, queue_removal};
    use ownhealth_core::jobs::reap_expired;
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let (sha_x, sha_y) = ("aa".repeat(32), "bb".repeat(32));
    let mut conn = f.db.pool.acquire().await?;
    // Existing queued removals for X and Y so ON CONFLICT DO UPDATE takes row locks on them.
    queue_removal(&mut conn, hh, alex, &sha_x).await?;
    queue_removal(&mut conn, hh, alex, &sha_y).await?;
    // Push their run_after into the future so we can see whether the reaper's enqueue touched them.
    sqlx::query("update job set run_after = now() + interval '1 hour' where kind = $1")
        .bind(REMOVE_UPLOAD_JOB)
        .execute(&mut *conn)
        .await?;
    // Two expired running jobs at max_attempts: job 1 (lower id) holds Y, job 2 (higher id) holds X.
    for sha in [&sha_y, &sha_x] {
        sqlx::query(
            "insert into job (queue, kind, payload, state, attempts, max_attempts, locked_by, locked_until) \
             values ('core', 'import.fhir', $1, 'running', 5, 5, 'dead-worker', now() - interval '1 minute')",
        )
        .bind(json!({"household_id": hh, "profile_id": alex, "blob_sha256": sha}))
        .execute(&mut *conn)
        .await?;
    }
    // Another transaction locks X first (canonical order: X then Y), without modifying run_after.
    let mut other = f.db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '10s'")
        .execute(&mut *other)
        .await?;
    sqlx::query("select id from job where kind = $1 and payload->>'blob' = $2 for update")
        .bind(REMOVE_UPLOAD_JOB)
        .bind(&sha_x)
        .fetch_one(&mut *other)
        .await?;

    let pool = f.db.pool.clone();
    let reaper = tokio::spawn(async move { reap_expired(&pool).await });

    // Wait until the reaper is blocked waiting on X.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity where wait_event_type = 'Lock' and datname = current_database()",
        )
        .fetch_one(&f.db.pool)
        .await?;
        if waiting > 0 {
            break;
        }
        anyhow::ensure!(std::time::Instant::now() < deadline, "reaper never waited on X");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    // Now `other` locks Y. If the reaper kept Y locked from job 1, PostgreSQL raises a deadlock:
    // either `other` fails here, or the reaper's savepoint rolls back and X's removal stays untouched.
    sqlx::query("select id from job where kind = $1 and payload->>'blob' = $2 for update")
        .bind(REMOVE_UPLOAD_JOB)
        .bind(&sha_y)
        .fetch_one(&mut *other)
        .await?;
    other.commit().await?;
    let reaped = reaper.await??;
    assert_eq!(reaped, 2);
    // Both removal jobs must have been folded to run_after <= now().
    let due: i64 = sqlx::query_scalar(
        "select count(*) from job where kind = $1 and state = 'queued' and run_after <= now() + interval '5 seconds'",
    )
    .bind(REMOVE_UPLOAD_JOB)
    .fetch_one(&f.db.pool)
    .await?;
    assert_eq!(due, 2, "both expired jobs must queue their removal without deadlock");
    Ok(())
}

/// Pre-staged files landed under `land_staged_held` stay intact when a hold expires before landing
/// (so the caller can take a fresh hold without re-staging), and if the transaction rolls back after
/// landing, the hold cleans up the unreferenced file.
#[tokio::test]
async fn land_staged_held_retries_lapsed_hold_and_cleans_up_on_rollback() -> Result<()> {
    use ownhealth_core::blobs::{ClaimMode, claim_writes, hold_files, hold_request_files, land_staged_held};
    let f = Fixture::new().await?;
    let (hh, alex) = (f.family.household_id, f.family.profile("alex"));
    let owner = BlobOwner::Profile(alex);
    let staged_one = f.blobs.stage(owner, &b"synthetic staged label photo"[..])?;
    let sha = staged_one.sha256().to_string();
    let mut staged = vec![staged_one];

    let mut conn = f.db.pool.acquire().await?;
    // First hold expires and runs before landing: land_staged_held returns None and keeps `staged`.
    let lapsed = hold_files(&mut conn, hh, alex, &[sha.as_str()], chrono::Utc::now()).await?;
    assert_eq!(run_removals(&f).await?, 1);
    let mut tx = f.db.pool.begin().await?;
    let claim = claim_writes(&mut tx, &[(owner, sha.as_str())], ClaimMode::Write).await?;
    assert!(
        land_staged_held(&mut tx, claim, &lapsed, &mut staged).await?.is_none(),
        "lapsed hold must refuse landing"
    );
    assert_eq!(staged.len(), 1, "staged file must stay intact for retry");
    tx.rollback().await?;

    // Fresh hold lands the already-staged file; rolling back the tx leaves the hold to remove it.
    let fresh = hold_request_files(&mut conn, hh, alex, &[sha.as_str()]).await?;
    let mut tx = f.db.pool.begin().await?;
    let claim = claim_writes(&mut tx, &[(owner, sha.as_str())], ClaimMode::Write).await?;
    let landed = land_staged_held(&mut tx, claim, &fresh, &mut staged).await?;
    assert!(landed.is_some());
    assert!(staged.is_empty());
    tx.rollback().await?;
    assert!(f.blobs.exists(owner, &sha));
    holds_end(&f, &sha).await?;
    assert_eq!(run_removals(&f).await?, 1);
    assert!(!f.blobs.exists(owner, &sha), "hold must remove file after rollback");
    Ok(())
}
