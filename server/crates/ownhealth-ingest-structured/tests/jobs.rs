//! A structured-import job whose file is not stored fails for good (`tests/test_jobs.py`
//! `test_a_structured_import_with_no_stored_blob_fails_for_good`).

mod common;

use std::sync::Arc;

use common::{Env, R};
use ownhealth_core::jobs::{EnqueueOptions, Job, JobContext, JobError, claim, complete, enqueue, fail, reap_expired};
use ownhealth_ingest_structured::jobs::import_fhir_job;
use serde_json::{Value, json};

fn job(payload: Value) -> Job {
    Job {
        id: 0,
        queue: "core".into(),
        kind: "import.fhir_bundle".into(),
        payload,
        attempts: 1,
        max_attempts: 5,
        dedupe_key: None,
    }
}

#[tokio::test]
async fn a_structured_import_with_no_stored_blob_fails_for_good() -> R {
    let env = Env::new().await?;
    let settings = Arc::new(env.db.settings(env.dir.path())?);
    let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
    for payload in [
        json!({"household_id": "x", "profile_id": "y"}), // no blob_sha256
        json!({"blob_sha256": "ab".repeat(32), "household_id": "x", "profile_id": "y"}), // not stored
        json!({"blob_sha256": "not-hex", "household_id": "x", "profile_id": "y"}),
    ] {
        let Err(e) = import_fhir_job(ctx.clone(), job(payload.clone())).await else {
            panic!("{payload}: the job succeeded");
        };
        assert!(e.permanent, "{payload}: {e} is retryable");
        assert_eq!(e.type_name, "PermanentJobError", "{payload}");
    }
    Ok(())
}

async fn wait_for_blocked_lock(pool: &sqlx::PgPool) -> R {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_locks l join pg_stat_activity a on a.pid = l.pid              where not l.granted and a.datname = current_database()",
        )
        .fetch_one(pool)
        .await?;
        if waiting > 0 {
            return Ok(());
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker never blocked on the held profile lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn ccda_blob_job_locks_profile_before_reactivating_document() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_ingest_structured::ccda::{MIME, import_ccda_job};

    let env = Env::new().await?;
    let mut tx = env.db.pool.begin().await?;
    let fam = common::family(&mut tx).await?;
    let alex = fam.profile("alex");
    let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ClinicalDocument xmlns="urn:hl7-org:v3">
  <title>Synthetic Continuity Summary</title>
  <component><structuredBody/></component>
</ClinicalDocument>"#;
    let sha = env.blobs.put_bytes(BlobOwner::Profile(alex), xml)?;
    let doc = create_document(
        &mut tx,
        &NewDocument::upload(fam.household_id, Some(alex), &sha, MIME, xml.len() as i64),
    )
    .await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let settings = Arc::new(env.db.settings(env.dir.path())?);
    let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
    let ccda_job = Job {
        id: 0,
        queue: "core".into(),
        kind: "import.ccda".into(),
        payload: json!({
            "household_id": fam.household_id.to_string(),
            "profile_id": alex.to_string(),
            "blob_sha256": sha,
            "filename": "summary.xml",
        }),
        attempts: 1,
        max_attempts: 5,
        dedupe_key: None,
    };

    let mut del_tx = env.db.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for update")
        .bind(alex)
        .execute(&mut *del_tx)
        .await?;

    let job_task = tokio::spawn(async move { import_ccda_job(ctx, ccda_job).await });
    wait_for_blocked_lock(&env.db.pool).await?;

    // Simulating delete_profile deleting the retracted document while holding profile FOR UPDATE:
    // if import_ccda_job locked the retracted document inside document_for first, this deadlocks (40P01).
    sqlx::query("delete from document where profile_id = $1")
        .bind(alex)
        .execute(&mut *del_tx)
        .await?;
    del_tx.commit().await?;

    let res = job_task.await?;
    assert!(res.is_ok(), "blob job failed (likely deadlock): {res:?}");
    Ok(())
}

#[tokio::test]
async fn apple_health_blob_job_locks_profile_before_reactivating_document() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
    use ownhealth_ingest_structured::jobs::import_apple_health_job;

    let env = Env::new().await?;
    let mut tx = env.db.pool.begin().await?;
    let fam = common::family(&mut tx).await?;
    let alex = fam.profile("alex");
    let mut buf = std::io::Cursor::new(Vec::new());
    write_export_to(
        &mut buf,
        &ExportSpec {
            days: 1,
            ..ExportSpec::default()
        },
    )?;
    let zip_bytes = buf.into_inner();
    let sha = env.blobs.put_bytes(BlobOwner::Profile(alex), &zip_bytes)?;
    let doc = create_document(
        &mut tx,
        &NewDocument::upload(
            fam.household_id,
            Some(alex),
            &sha,
            "application/zip",
            zip_bytes.len() as i64,
        ),
    )
    .await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let settings = Arc::new(env.db.settings(env.dir.path())?);
    let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
    let ah_job = Job {
        id: 0,
        queue: "core".into(),
        kind: "import.apple_health".into(),
        payload: json!({
            "household_id": fam.household_id.to_string(),
            "profile_id": alex.to_string(),
            "blob_sha256": sha,
            "filename": "export.zip",
        }),
        attempts: 1,
        max_attempts: 5,
        dedupe_key: None,
    };

    let mut del_tx = env.db.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for update")
        .bind(alex)
        .execute(&mut *del_tx)
        .await?;

    let job_task = tokio::spawn(async move { import_apple_health_job(ctx, ah_job).await });
    wait_for_blocked_lock(&env.db.pool).await?;

    // Deleting the retracted document while holding profile FOR UPDATE must not deadlock (40P01).
    sqlx::query("delete from document where profile_id = $1")
        .bind(alex)
        .execute(&mut *del_tx)
        .await?;
    del_tx.commit().await?;

    let res = job_task.await?;
    assert!(res.is_ok(), "blob job failed (likely deadlock): {res:?}");
    Ok(())
}

#[tokio::test]
async fn lock_profile_then_document_releases_old_profile_lock_and_bounds_retries() -> R {
    use ownhealth_core::Error;
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_ingest_structured::jobs::{MAX_REASSIGN_RETRIES, lock_profile_then_document};

    let env = Env::new().await?;
    let mut setup_tx = env.db.pool.begin().await?;
    let fam = common::family(&mut setup_tx).await?;
    let alex = fam.profile("alex");
    let sam = fam.profile("sam");
    let lucia = fam.profile("lucia");
    let leo = fam.profile("carmen");
    let sha = env.blobs.put_bytes(BlobOwner::Profile(alex), b"{}")?;
    let doc = create_document(
        &mut setup_tx,
        &NewDocument::upload(fam.household_id, Some(alex), &sha, "application/fhir+json", 2),
    )
    .await?;
    setup_tx.commit().await?;

    // Part A: when a document is reassigned once, rolling back the savepoint releases Alex's
    // tentative profile lock before locking Sam.
    let mut move_tx = env.db.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for update")
        .bind(alex)
        .execute(&mut *move_tx)
        .await?;

    let pool1 = env.db.pool.clone();
    let doc_id = doc.id;
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let lock_task = tokio::spawn(async move {
        let mut tx = pool1.begin().await?;
        let locked = lock_profile_then_document(&mut tx, doc_id, None).await?;
        let _ = done_tx.send(locked.map(|d| d.profile_id));
        let _ = release_rx.await;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    });

    wait_for_blocked_lock(&env.db.pool).await?;
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(sam)
        .bind(doc.id)
        .execute(&mut *move_tx)
        .await?;
    move_tx.commit().await?;

    let locked_owner = done_rx.await?;
    assert_eq!(locked_owner, Some(Some(sam)));

    // While lock_task's transaction is still open, Alex's profile must be unlocked!
    let mut check_tx = env.db.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for update nowait")
        .bind(alex)
        .execute(&mut *check_tx)
        .await
        .expect("old profile lock was not released by savepoint rollback");
    check_tx.rollback().await?;

    let _ = release_tx.send(());
    lock_task.await??;

    // Part B: repeated reassignments hit MAX_REASSIGN_RETRIES (3) and fail cleanly.
    assert_eq!(MAX_REASSIGN_RETRIES, 3);
    let chain = [sam, lucia, leo, alex];
    let mut hold_tx = env.db.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for update")
        .bind(chain[0])
        .execute(&mut *hold_tx)
        .await?;

    let pool2 = env.db.pool.clone();
    let retry_task = tokio::spawn(async move {
        let mut tx = pool2.begin().await?;
        let res = lock_profile_then_document(&mut tx, doc_id, None).await;
        tx.rollback().await?;
        Ok::<_, anyhow::Error>(res)
    });

    for window in chain.windows(2) {
        let next_profile = window[1];
        wait_for_blocked_lock(&env.db.pool).await?;
        // Lock the next profile FOR NO KEY UPDATE so lock_profile_for_update blocks on it while
        // hold_tx's FK check (FOR KEY SHARE) on UPDATE document.profile_id proceeds without waiting.
        let mut next_tx = env.db.pool.begin().await?;
        sqlx::query("select 1 from profile where id = $1 for no key update")
            .bind(next_profile)
            .execute(&mut *next_tx)
            .await?;
        sqlx::query("update document set profile_id = $1 where id = $2")
            .bind(next_profile)
            .bind(doc.id)
            .execute(&mut *hold_tx)
            .await?;
        hold_tx.commit().await?;
        hold_tx = next_tx;
    }
    hold_tx.rollback().await?;

    let err = retry_task
        .await??
        .expect_err("expected retry bound error after 3 reassignments");
    match err {
        Error::Lifecycle(msg) => assert!(msg.contains("reassigned repeatedly"), "{msg}"),
        other => panic!("expected Error::Lifecycle, got {other:?}"),
    }
    Ok(())
}

async fn apple_health_job(conn: &mut sqlx::PgConnection, payload: Value) -> anyhow::Result<Job> {
    let kind = "import.apple_health";
    let id = enqueue(conn, kind, &payload, EnqueueOptions::default())
        .await?
        .expect("no dedupe key");
    Ok(Job {
        id,
        queue: "core".into(),
        kind: kind.into(),
        payload,
        attempts: 1,
        max_attempts: 3,
        dedupe_key: None,
    })
}

#[tokio::test]
async fn blob_backed_apple_health_retry_returns_stored_summary_after_document_changes() -> R {
    let env = Env::new().await?;
    let mut tx = env.db.pool.begin().await?;
    let fam = common::family(&mut tx).await?;
    let alex = fam.profile("alex");
    let raw = b"not a valid zip archive";
    let sha = env
        .blobs
        .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), raw)?;
    let doc = ownhealth_core::documents::create_document(
        &mut tx,
        &ownhealth_core::documents::NewDocument {
            filename: Some("export.zip"),
            channel: "apple_health",
            ..ownhealth_core::documents::NewDocument::upload(
                fam.household_id,
                Some(alex),
                &sha,
                "application/zip",
                raw.len() as i64,
            )
        },
    )
    .await?;
    let stored = json!({
        "document_id": doc.id.to_string(),
        "accepted": 7,
        "queued": 0,
        "skipped": 1,
        "unmapped": 0,
        "reasons": {}
    });
    sqlx::query("update document set flags = flags || jsonb_build_object('import', cast($1 as jsonb)) where id = $2")
        .bind(&stored)
        .bind(doc.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let settings = Arc::new(env.db.settings(env.dir.path())?);
    let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
    let payload = json!({
        "household_id": fam.household_id.to_string(),
        "profile_id": alex.to_string(),
        "blob_sha256": sha,
        "filename": "export.zip",
    });
    let mut c = env.db.pool.acquire().await?;
    let mut job = apple_health_job(&mut c, payload).await?;
    sqlx::query("update job set result = $2 where id = $1")
        .bind(job.id)
        .bind(&stored)
        .execute(&mut *c)
        .await?;
    drop(c);
    job.attempts = 2;
    for (status, profile) in [("active", alex), ("retracted", alex), ("active", fam.profile("sam"))] {
        sqlx::query(
            "update document set status = $1, profile_id = $2,
             flags = case when $1 = 'active' and $2 = $4 then flags else flags - 'import' end where id = $3",
        )
        .bind(status)
        .bind(profile)
        .bind(doc.id)
        .bind(alex)
        .execute(&env.db.pool)
        .await?;
        let out = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx.clone(), job.clone())
            .await
            .unwrap_or_else(|err| panic!("retry must return the stored summary for {status} on {profile}: {err}"));
        assert_eq!(out.as_ref(), Some(&stored));
    }
    Ok(())
}

#[tokio::test]
async fn blob_backed_apple_health_retry_ignores_replacement_document_from_another_job() -> R {
    let env = Env::new().await?;
    let mut tx = env.db.pool.begin().await?;
    let fam = common::family(&mut tx).await?;
    let alex = fam.profile("alex");
    let raw = b"not a valid zip archive";
    let sha = env
        .blobs
        .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), raw)?;
    // The same bytes appear under a new document after the first document was removed.
    let replacement = ownhealth_core::documents::create_document(
        &mut tx,
        &ownhealth_core::documents::NewDocument {
            filename: Some("export.zip"),
            channel: "apple_health",
            ..ownhealth_core::documents::NewDocument::upload(
                fam.household_id,
                Some(alex),
                &sha,
                "application/zip",
                raw.len() as i64,
            )
        },
    )
    .await?;
    let stored = json!({
        "document_id": replacement.id.to_string(),
        "accepted": 7,
        "queued": 0,
        "skipped": 0,
        "unmapped": 0,
        "reasons": {}
    });
    sqlx::query("update document set flags = flags || jsonb_build_object('import', cast($1 as jsonb)) where id = $2")
        .bind(&stored)
        .bind(replacement.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let settings = Arc::new(env.db.settings(env.dir.path())?);
    let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
    let payload = json!({
        "household_id": fam.household_id.to_string(),
        "profile_id": alex.to_string(),
        "blob_sha256": sha,
        "filename": "export.zip",
    });
    let mut c = env.db.pool.acquire().await?;
    let mut old_job = apple_health_job(&mut c, payload).await?;
    let mut old_result = stored;
    old_result["document_id"] = json!(uuid::Uuid::new_v4());
    old_result["accepted"] = json!(3);
    sqlx::query("update job set result = $2 where id = $1")
        .bind(old_job.id)
        .bind(&old_result)
        .execute(&mut *c)
        .await?;
    drop(c);
    old_job.attempts = 2;
    let out = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx, old_job).await?;
    assert_eq!(out, Some(old_result));
    Ok(())
}

#[tokio::test]
async fn blob_backed_apple_health_fresh_upload_records_document_source_even_when_already_imported() -> R {
    use std::io::Write;

    let env = Env::new().await?;
    let mut tx = env.db.pool.begin().await?;
    let fam = common::family(&mut tx).await?;
    let alex = fam.profile("alex");
    tx.commit().await?;

    let xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><HealthData><Record type=\"HKQuantityTypeIdentifierHeartRate\" sourceName=\"Watch\" unit=\"count/min\" startDate=\"2026-11-01 08:00:00 +0000\" endDate=\"2026-11-01 08:00:00 +0000\" value=\"64\"/></HealthData>";
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        z.start_file(
            "apple_health_export/export.xml",
            zip::write::SimpleFileOptions::default(),
        )?;
        z.write_all(xml)?;
        z.finish()?;
    }
    let sha = env
        .blobs
        .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), &buf.into_inner())?;

    let settings = Arc::new(env.db.settings(env.dir.path())?);
    let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
    let payload = json!({
        "household_id": fam.household_id.to_string(),
        "profile_id": alex.to_string(),
        "blob_sha256": sha,
        "filename": "export.zip",
    });
    let mut c = env.db.pool.acquire().await?;
    let first_job = apple_health_job(&mut c, payload.clone()).await?;
    let second_job = apple_health_job(&mut c, payload).await?;
    drop(c);
    let first = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx.clone(), first_job)
        .await?
        .expect("first import summary");
    let doc_id = uuid::Uuid::parse_str(first["document_id"].as_str().expect("document_id"))?;
    let before: i64 = sqlx::query_scalar("select count(*) from document_source where document_id = $1")
        .bind(doc_id)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(before, 1);

    // A second fresh upload of the same export must still record its document_source arrival row.
    let second = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx.clone(), second_job.clone())
        .await?
        .expect("second import summary");
    assert!(first["reasons"]["already_imported"].is_null(), "{first}");
    let mut repeat = first.clone();
    repeat["reasons"]["already_imported"] = json!(1);
    assert_eq!(second, repeat, "the first counts, marked as a repeat");
    let after: i64 = sqlx::query_scalar("select count(*) from document_source where document_id = $1")
        .bind(doc_id)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(
        after, 2,
        "fresh duplicate upload must record a second document_source row"
    );
    let retry = Job {
        attempts: 2,
        ..second_job
    };
    let replayed = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx, retry).await?;
    assert_eq!(replayed, Some(second));
    let after_retry: i64 = sqlx::query_scalar("select count(*) from document_source where document_id = $1")
        .bind(doc_id)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(
        after_retry, 2,
        "retrying the second job must not record another arrival"
    );
    Ok(())
}

/// One FHIR and one C-CDA file, each with the kind of its import job.
fn record_files() -> [(&'static str, &'static [u8]); 2] {
    [
        (
            "import.fhir_bundle",
            include_bytes!("../../../../fixtures/fhir/ips-alex.json"),
        ),
        (
            ownhealth_ingest_structured::ccda::JOB,
            include_bytes!("../../../../fixtures/ccda/ccd-2.xml"),
        ),
    ]
}

async fn run_record_job(ctx: &JobContext, job: &Job) -> anyhow::Result<Value> {
    let out = if job.kind == ownhealth_ingest_structured::ccda::JOB {
        ownhealth_ingest_structured::ccda::import_ccda_job(ctx.clone(), job.clone()).await?
    } else {
        import_fhir_job(ctx.clone(), job.clone()).await?
    };
    Ok(out.expect("import summary"))
}

async fn record_job(env: &Env, fam: &ownhealth_core::demo::Family, kind: &str, bytes: &[u8]) -> anyhow::Result<Job> {
    let alex = fam.profile("alex");
    let sha = env
        .blobs
        .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), bytes)?;
    let payload = json!({
        "household_id": fam.household_id.to_string(),
        "profile_id": alex.to_string(),
        "blob_sha256": sha,
        "filename": "record",
    });
    let mut c = env.db.pool.acquire().await?;
    let id = enqueue(&mut c, kind, &payload, EnqueueOptions::default())
        .await?
        .expect("no dedupe key");
    Ok(Job {
        id,
        kind: kind.into(),
        ..job(payload)
    })
}

#[tokio::test]
async fn a_record_file_sent_again_is_a_repeat_and_a_retry_of_its_import_is_not() -> R {
    for (kind, bytes) in record_files() {
        let env = Env::new().await?;
        let mut tx = env.db.pool.begin().await?;
        let fam = common::family(&mut tx).await?;
        tx.commit().await?;
        let settings = Arc::new(env.db.settings(env.dir.path())?);
        let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
        let first_job = record_job(&env, &fam, kind, bytes).await?;
        let second_job = record_job(&env, &fam, kind, bytes).await?;

        let first = run_record_job(&ctx, &first_job).await?;
        let counted = ["accepted", "queued"].map(|k| first[k].as_i64().unwrap_or(0));
        assert!(counted.iter().sum::<i64>() > 0, "{kind}: {first}");
        assert!(first["reasons"]["already_imported"].is_null(), "{kind}: {first}");

        // the job that saved the entries, by a second worker at once and by a later attempt
        for attempts in [1, 2] {
            let retry = Job {
                attempts,
                ..first_job.clone()
            };
            assert_eq!(run_record_job(&ctx, &retry).await?, first, "{kind}: attempt {attempts}");
        }

        let mut repeat = first.clone();
        repeat["reasons"]["already_imported"] = json!(1);
        assert_eq!(run_record_job(&ctx, &second_job).await?, repeat, "{kind}");
        let retry = Job {
            attempts: 2,
            ..second_job
        };
        assert_eq!(
            run_record_job(&ctx, &retry).await?,
            repeat,
            "{kind}: a repeat stays one"
        );
        let stored: Value = sqlx::query_scalar("select flags->'import' from document")
            .fetch_one(&env.db.pool)
            .await?;
        assert_eq!(stored, first, "{kind}: the document keeps the counts of its import");
    }
    Ok(())
}

#[tokio::test]
async fn a_retry_after_the_import_committed_does_not_bring_a_removed_file_back() -> R {
    for (kind, bytes) in record_files() {
        let env = Env::new().await?;
        let mut tx = env.db.pool.begin().await?;
        let fam = common::family(&mut tx).await?;
        tx.commit().await?;
        let settings = Arc::new(env.db.settings(env.dir.path())?);
        let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
        let first_job = record_job(&env, &fam, kind, bytes).await?;
        let first = run_record_job(&ctx, &first_job).await?;
        sqlx::query("update document set status = 'retracted', flags = flags - 'import'")
            .execute(&env.db.pool)
            .await?;
        let retry = Job {
            attempts: 2,
            ..first_job
        };
        assert_eq!(run_record_job(&ctx, &retry).await?, first, "{kind}");
        let status: String = sqlx::query_scalar("select status from document")
            .fetch_one(&env.db.pool)
            .await?;
        assert_eq!(status, "retracted", "{kind}");
    }
    Ok(())
}

/// The lease ran out while the first worker still held the profile, so a second one waits for it. The
/// import is saved and its file removed before the second worker goes on.
#[tokio::test]
async fn a_worker_that_waited_for_the_import_does_not_bring_a_removed_file_back() -> R {
    for (kind, bytes) in record_files() {
        let env = Env::new().await?;
        let mut tx = env.db.pool.begin().await?;
        let fam = common::family(&mut tx).await?;
        tx.commit().await?;
        let settings = Arc::new(env.db.settings(env.dir.path())?);
        let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
        let first_job = record_job(&env, &fam, kind, bytes).await?;
        let first = run_record_job(&ctx, &first_job).await?;

        // the state before the first worker's commit: the profile is locked, the job has no answer
        sqlx::query("update job set result = null where id = $1")
            .bind(first_job.id)
            .execute(&env.db.pool)
            .await?;
        let mut held = env.db.pool.begin().await?;
        ownhealth_ingest_structured::jobs::lock_history_then_profile(&mut held, fam.profile("alex")).await?;
        let second = Job {
            attempts: 2,
            ..first_job.clone()
        };
        let waiting = tokio::spawn(async move { run_record_job(&ctx, &second).await });
        wait_for_blocked_lock(&env.db.pool).await?;
        sqlx::query("update job set result = $2 where id = $1")
            .bind(first_job.id)
            .bind(&first)
            .execute(&mut *held)
            .await?;
        sqlx::query("update document set status = 'retracted', flags = flags - 'import'")
            .execute(&mut *held)
            .await?;
        held.commit().await?;

        assert_eq!(waiting.await??, first, "{kind}");
        let status: String = sqlx::query_scalar("select status from document")
            .fetch_one(&env.db.pool)
            .await?;
        assert_eq!(status, "retracted", "{kind}");
    }
    Ok(())
}

/// A job of a stored document whose first run saved its answer: the job and that answer.
async fn imported_document_job(
    env: &Env,
    ctx: &JobContext,
    fam: &ownhealth_core::demo::Family,
    kind: &str,
    bytes: &[u8],
) -> anyhow::Result<(Job, Value)> {
    let (mime, channel) = if kind == ownhealth_ingest_structured::ccda::JOB {
        (ownhealth_ingest_structured::ccda::MIME, "ccda")
    } else {
        ("application/fhir+json", "fhir")
    };
    let mut job = record_job(env, fam, kind, bytes).await?;
    let mut tx = env.db.pool.begin().await?;
    let doc = ownhealth_ingest_structured::jobs::document_for(&mut tx, &env.blobs, &job.payload, mime, channel).await?;
    tx.commit().await?;
    job.payload["document_id"] = json!(doc);
    // a value without a document is no answer of an import: the first run writes over it
    set_job_result(&env.db.pool, &job, &json!({"read": 1})).await?;
    let first = run_record_job(ctx, &job).await?;
    let counted = ["accepted", "queued"].map(|k| first[k].as_i64().unwrap_or(0));
    assert!(counted.iter().sum::<i64>() > 0, "{kind}: {first}");
    assert_eq!(job_result(&env.db.pool, &job).await?, first, "{kind}");
    Ok((job, first))
}

async fn set_job_result(conn: impl sqlx::PgExecutor<'_>, job: &Job, result: &Value) -> R {
    sqlx::query("update job set result = $2 where id = $1")
        .bind(job.id)
        .bind(result)
        .execute(conn)
        .await?;
    Ok(())
}

async fn job_result(pool: &sqlx::PgPool, job: &Job) -> anyhow::Result<Value> {
    Ok(sqlx::query_scalar("select result from job where id = $1")
        .bind(job.id)
        .fetch_one(pool)
        .await?)
}

/// The first worker of a stored document's job stops before it has a lock, and its lease ends. A second
/// one imports the file, and a person withdraws it. The first worker then finds a withdrawn file: the
/// job keeps the counts of the import.
#[tokio::test]
async fn a_late_worker_that_finds_the_file_withdrawn_keeps_the_saved_answer() -> R {
    for (kind, bytes) in record_files() {
        let env = Env::new().await?;
        let mut tx = env.db.pool.begin().await?;
        let fam = common::family(&mut tx).await?;
        tx.commit().await?;
        let settings = Arc::new(env.db.settings(env.dir.path())?);
        let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
        let (job, first) = imported_document_job(&env, &ctx, &fam, kind, bytes).await?;

        // the state before the second worker's commit: the profile is locked, the job has no answer
        set_job_result(&env.db.pool, &job, &Value::Null).await?;
        let mut held = env.db.pool.begin().await?;
        ownhealth_ingest_structured::jobs::lock_history_then_profile(&mut held, fam.profile("alex")).await?;
        let late = job.clone();
        let waiting = tokio::spawn(async move { run_record_job(&ctx, &late).await });
        wait_for_blocked_lock(&env.db.pool).await?;
        set_job_result(&mut *held, &job, &first).await?;
        sqlx::query("update document set status = 'retracted', flags = flags - 'import'")
            .execute(&mut *held)
            .await?;
        held.commit().await?;

        assert_eq!(waiting.await??, first, "{kind}: the late worker's answer");
        assert_eq!(job_result(&env.db.pool, &job).await?, first, "{kind}: the job's answer");
    }
    Ok(())
}

/// Both workers write at the same time: the late one waits for the job row that the other one has
/// written and not yet committed, and then leaves that answer.
#[tokio::test]
async fn a_worker_that_waits_to_write_its_answer_leaves_the_one_saved_meanwhile() -> R {
    for (kind, bytes) in record_files() {
        let env = Env::new().await?;
        let mut tx = env.db.pool.begin().await?;
        let fam = common::family(&mut tx).await?;
        tx.commit().await?;
        let settings = Arc::new(env.db.settings(env.dir.path())?);
        let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
        let (job, first) = imported_document_job(&env, &ctx, &fam, kind, bytes).await?;

        set_job_result(&env.db.pool, &job, &Value::Null).await?;
        sqlx::query("update document set status = 'retracted', flags = flags - 'import'")
            .execute(&env.db.pool)
            .await?;
        let mut writing = env.db.pool.begin().await?;
        set_job_result(&mut *writing, &job, &first).await?;
        let late = job.clone();
        let waiting = tokio::spawn(async move { run_record_job(&ctx, &late).await });
        wait_for_blocked_lock(&env.db.pool).await?;
        writing.commit().await?;

        assert_eq!(waiting.await??, first, "{kind}: the late worker's answer");
        assert_eq!(job_result(&env.db.pool, &job).await?, first, "{kind}: the job's answer");
    }
    Ok(())
}

/// The worker stops on the last attempt, after the commit that saved the entries and before the job is marked
/// done, or it fails there. The job is done, and nobody is told that the import failed. A last attempt that
/// saved no answer still ends dead.
#[tokio::test]
async fn a_last_attempt_that_saved_the_entries_ends_done() -> R {
    for (kind, bytes) in record_files() {
        for (saved, expired) in [(true, true), (true, false), (false, true)] {
            let case = format!("{kind}, saved {saved}, expired {expired}");
            let env = Env::new().await?;
            let pool = &env.db.pool;
            let mut tx = pool.begin().await?;
            let fam = common::family(&mut tx).await?;
            tx.commit().await?;
            let settings = Arc::new(env.db.settings(env.dir.path())?);
            let ctx = JobContext::new(pool.clone(), settings, env.blobs.clone());
            let id = record_job(&env, &fam, kind, bytes).await?.id;
            sqlx::query("update job set max_attempts = 1 where id = $1")
                .bind(id)
                .execute(pool)
                .await?;
            let last = claim(pool, "core", &ctx.worker_id, Some(&[kind.into()]))
                .await?
                .expect("claimed import");
            assert_eq!((last.id, last.attempts), (id, last.max_attempts), "{case}");
            let answer = if saved {
                run_record_job(&ctx, &last).await?
            } else {
                let read = json!({"read": 1});
                set_job_result(pool, &last, &read).await?;
                read
            };

            if expired {
                sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
                    .bind(id)
                    .execute(pool)
                    .await?;
                assert_eq!(reap_expired(pool).await?, 1, "{case}");
            } else {
                let lost = JobError::permanent("the connection was lost after the commit");
                assert_eq!(fail(pool, &last, &lost, &ctx.worker_id).await?, "done", "{case}");
            }
            let (state, result, error): (String, Value, Option<String>) =
                sqlx::query_as("select state, result, last_error from job where id = $1")
                    .bind(id)
                    .fetch_one(pool)
                    .await?;
            let told: i64 = sqlx::query_scalar("select count(*) from review_item where kind = 'job_failed'")
                .fetch_one(pool)
                .await?;
            let (ended, items) = if saved { ("done", 0) } else { ("dead", 1) };
            assert_eq!((state.as_str(), told), (ended, items), "{case}: {error:?}");
            assert_eq!((result, error.is_none()), (answer, saved), "{case}");
        }
    }
    Ok(())
}

/// An import on its last attempt that saved its entries, and whose worker stopped before the job was marked done.
struct Unmarked {
    env: Env,
    ctx: JobContext,
    fam: ownhealth_core::demo::Family,
    job: Job,
    doc: uuid::Uuid,
    /// Its file, stored for Alex.
    sha: String,
}

impl Unmarked {
    async fn new(kind: &str, bytes: &[u8]) -> anyhow::Result<Unmarked> {
        let env = Env::new().await?;
        ownhealth_auth::household::register();
        let pool = &env.db.pool;
        let mut tx = pool.begin().await?;
        let fam = common::family(&mut tx).await?;
        tx.commit().await?;
        let settings = Arc::new(env.db.settings(env.dir.path())?);
        let ctx = JobContext::new(pool.clone(), settings, env.blobs.clone());
        let id = record_job(&env, &fam, kind, bytes).await?.id;
        sqlx::query("update job set max_attempts = 1 where id = $1")
            .bind(id)
            .execute(pool)
            .await?;
        let job = claim(pool, "core", &ctx.worker_id, Some(&[kind.into()]))
            .await?
            .expect("claimed import");
        assert_eq!(job.id, id, "{kind}");
        let import = ownhealth_core::jobs::handler_for(kind).expect("import handler");
        let answer = import(ctx.clone(), job.clone()).await?.expect("import summary");
        let doc = answer["document_id"].as_str().expect("document").parse()?;
        let sha = job.str("blob_sha256").expect("file").to_string();
        Ok(Unmarked {
            env,
            ctx,
            fam,
            job,
            doc,
            sha,
        })
    }

    /// Ends the job, by the reaper once its lease is over (`expired`) or by its worker's failure. It is done, and
    /// nobody is told that the import failed.
    async fn end(&self, expired: bool, case: &str) -> R {
        let pool = &self.env.db.pool;
        if expired {
            sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
                .bind(self.job.id)
                .execute(pool)
                .await?;
            assert_eq!(reap_expired(pool).await?, 1, "{case}");
        } else {
            let lost = JobError::permanent("the connection was lost after the commit");
            let ended = fail(pool, &self.job, &lost, &self.ctx.worker_id).await?;
            assert_eq!(ended, "done", "{case}");
        }
        let ended: (String, i64) = sqlx::query_as(
            "select state, (select count(*) from review_item where kind = 'job_failed') from job where id = $1",
        )
        .bind(self.job.id)
        .fetch_one(pool)
        .await?;
        assert_eq!(ended, ("done".to_string(), 0), "{case}");
        Ok(())
    }

    /// Makes the job one whose commit did not let the file go, as one that an older version saved.
    async fn keep_the_file(&self) -> R {
        sqlx::query("update job set payload = payload - 'upload_released' where id = $1")
            .bind(self.job.id)
            .execute(&self.env.db.pool)
            .await?;
        Ok(())
    }

    /// Moves its document to Sam, and runs the removal of the old copy at once.
    async fn move_to_sam(&self, case: &str) -> R {
        let mut tx = self.env.db.pool.begin().await?;
        let (sam, user) = (self.fam.profile("sam"), self.fam.user("alex"));
        ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &self.env.blobs, self.doc, sam, user, None).await?;
        tx.commit().await?;
        let ran = self.drain(ownhealth_core::documents::DROP_MOVED_JOB).await?;
        assert_eq!(ran, 1, "{case}: the removal of the move");
        Ok(())
    }

    /// Runs the queued jobs of `kind`, and says how many ran.
    async fn drain(&self, kind: &str) -> anyhow::Result<usize> {
        Ok(ownhealth_core::jobs::drain(&self.ctx, "core", 10, Some(&[kind.to_string()])).await?)
    }

    fn has(&self, slug: &str) -> bool {
        let owner = ownhealth_core::blobs::BlobOwner::Profile(self.fam.profile(slug));
        self.env.blobs.exists(owner, &self.sha)
    }
}

/// A file of each kind of import that this crate runs and that saves its answer with its entries.
fn saving_imports() -> anyhow::Result<Vec<(&'static str, Vec<u8>)>> {
    use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
    let mut export = std::io::Cursor::new(Vec::new());
    write_export_to(
        &mut export,
        &ExportSpec {
            days: 1,
            ..ExportSpec::default()
        },
    )?;
    let records = record_files().map(|(kind, bytes)| (kind, bytes.to_vec()));
    let apple = ("import.apple_health", export.into_inner());
    Ok(records.into_iter().chain([apple]).collect())
}

/// The import saved its entries, and its document moved to another profile before the job was marked done. The
/// commit let the file go, so the removal of the move takes the old copy at once. A later run of the job finds no
/// file, and answers from what the import saved.
#[tokio::test]
async fn a_move_right_after_the_import_was_saved_takes_the_old_copy_along() -> R {
    for (kind, bytes) in saving_imports()? {
        let u = Unmarked::new(kind, &bytes).await?;
        u.move_to_sam(kind).await?;
        assert!(u.has("sam"), "{kind}: the moved document lost its file");
        assert!(!u.has("alex"), "{kind}: the old copy stayed");

        let again = Job {
            attempts: 2,
            ..u.job.clone()
        };
        let import = ownhealth_core::jobs::handler_for(kind).expect("import handler");
        let answer = import(u.ctx.clone(), again).await?.expect("saved summary");
        assert_eq!(answer, job_result(&u.env.db.pool, &u.job).await?, "{kind}");
        let documents: Vec<(uuid::Uuid, Option<uuid::Uuid>)> =
            sqlx::query_as("select id, profile_id from document where blob_sha256 = decode($1, 'hex')")
                .bind(&u.sha)
                .fetch_all(&u.env.db.pool)
                .await?;
        assert_eq!(documents, [(u.doc, Some(u.fam.profile("sam")))], "{kind}");
    }
    Ok(())
}

/// The same for a job whose commit did not let the file go, as one that an older version saved. The removal of the
/// move skips the old copy, because the job still names the file. The end of the job queues another one, and the old
/// copy goes.
#[tokio::test]
async fn a_saved_import_lets_go_of_a_file_whose_document_left_meanwhile() -> R {
    use ownhealth_core::blobs::REMOVE_UPLOAD_JOB;
    for (kind, bytes) in saving_imports()? {
        for expired in [true, false] {
            let case = format!("{kind}, expired {expired}");
            let u = Unmarked::new(kind, &bytes).await?;
            u.keep_the_file().await?;
            u.move_to_sam(&case).await?;
            assert!(u.has("alex"), "{case}: the file went while its import was running");

            u.end(expired, &case).await?;
            let removals = u.drain(REMOVE_UPLOAD_JOB).await?;
            assert!(u.has("sam"), "{case}: the moved document lost its file");
            assert_eq!((removals, u.has("alex")), (1, false), "{case}: the old copy");
        }
    }
    Ok(())
}

/// The same when the worker that ran the job marks it done as usual. When something holds the removal of the file at
/// that moment, the job stays running, and the pass after its lease ends it.
#[tokio::test]
async fn a_usual_end_lets_go_of_a_file_whose_document_left_meanwhile() -> R {
    use ownhealth_core::blobs::{REMOVE_UPLOAD_JOB, queue_removal};
    for (kind, bytes) in saving_imports()? {
        for busy in [false, true] {
            let case = format!("{kind}, busy {busy}");
            let u = Unmarked::new(kind, &bytes).await?;
            let pool = &u.env.db.pool;
            u.keep_the_file().await?;
            u.move_to_sam(&case).await?;
            assert!(u.has("alex"), "{case}: the file went while its import was running");

            let answer = job_result(pool, &u.job).await?;
            if busy {
                let mut holder = pool.begin().await?;
                queue_removal(
                    &mut *pool.acquire().await?,
                    u.fam.household_id,
                    u.fam.profile("alex"),
                    &u.sha,
                )
                .await?;
                let held = sqlx::query("select id from job where kind = $1 and state = 'queued' for update")
                    .bind(REMOVE_UPLOAD_JOB)
                    .execute(&mut *holder)
                    .await?;
                assert_eq!(held.rows_affected(), 1, "{case}: no removal to hold");
                let ended = complete(pool, &u.job, &u.ctx.worker_id, Some(&answer)).await;
                assert!(ended.is_err(), "{case}: it ended without the removal: {ended:?}");
                holder.rollback().await?;
                u.end(true, &case).await?;
            } else {
                assert!(complete(pool, &u.job, &u.ctx.worker_id, Some(&answer)).await?, "{case}");
            }
            assert_eq!(job_result(pool, &u.job).await?, answer, "{case}");
            let removals = u.drain(REMOVE_UPLOAD_JOB).await?;
            assert!(u.has("sam"), "{case}: the moved document lost its file");
            assert_eq!((removals, u.has("alex")), (1, false), "{case}: the old copy");
        }
    }
    Ok(())
}

/// The usual end leaves the file of a document that is still there. It queues a removal only when the import has not
/// let the file go, and that removal keeps the file as well.
#[tokio::test]
async fn a_usual_end_keeps_the_file_of_its_document() -> R {
    use ownhealth_core::blobs::REMOVE_UPLOAD_JOB;
    for (kind, bytes) in saving_imports()? {
        for (let_go, expected) in [(true, 0), (false, 1)] {
            let case = format!("{kind}, let go {let_go}");
            let u = Unmarked::new(kind, &bytes).await?;
            if !let_go {
                u.keep_the_file().await?;
            }
            let answer = job_result(&u.env.db.pool, &u.job).await?;
            assert!(
                complete(&u.env.db.pool, &u.job, &u.ctx.worker_id, Some(&answer)).await?,
                "{case}"
            );
            let removals = u.drain(REMOVE_UPLOAD_JOB).await?;
            assert_eq!((removals, u.has("alex")), (expected, true), "{case}");
        }
    }
    Ok(())
}

/// The document of a saved import is still there, so its file stays when the job ends and a removal runs.
#[tokio::test]
async fn a_saved_import_keeps_the_file_of_its_document() -> R {
    use ownhealth_core::blobs::{REMOVE_UPLOAD_JOB, queue_removal};
    for (kind, bytes) in saving_imports()? {
        let u = Unmarked::new(kind, &bytes).await?;
        u.end(true, kind).await?;
        // a removal runs in any case; it is the same one when the job queued it already
        let mut c = u.env.db.pool.acquire().await?;
        queue_removal(&mut c, u.fam.household_id, u.fam.profile("alex"), &u.sha).await?;
        drop(c);
        assert_eq!(u.drain(REMOVE_UPLOAD_JOB).await?, 1, "{kind}");
        assert!(u.has("alex"), "{kind}: the document lost its file");
    }
    Ok(())
}

#[tokio::test]
async fn an_apple_health_import_writes_its_answer_on_no_job_of_another_kind() -> R {
    let (env, ctx, job) = apple_health_export_on_final_attempt(true).await?;
    sqlx::query("update job set kind = 'import.fhir_bundle' where id = $1")
        .bind(job.id)
        .execute(&env.db.pool)
        .await?;
    let done = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx, job.clone()).await?;
    assert!(done.is_some_and(|d| d["document_id"].is_string()));
    let result: Option<Value> = sqlx::query_scalar("select result from job where id = $1")
        .bind(job.id)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(result, None);
    Ok(())
}

#[tokio::test]
async fn a_queued_apple_health_document_that_was_imported_before_is_a_repeat() -> R {
    let (env, ctx, first_job) = apple_health_export_on_final_attempt(true).await?;
    let mut c = env.db.pool.acquire().await?;
    let second_job = apple_health_job(&mut c, first_job.payload.clone()).await?;
    drop(c);
    let run = ownhealth_ingest_structured::jobs::import_apple_health_job;
    let first = run(ctx.clone(), first_job).await?.expect("first import summary");
    assert!(first["reasons"]["already_imported"].is_null(), "{first}");
    let mut repeat = first;
    repeat["reasons"]["already_imported"] = json!(1);
    assert_eq!(run(ctx, second_job).await?, Some(repeat));
    Ok(())
}

async fn apple_health_export_on_final_attempt(document_backed: bool) -> anyhow::Result<(Env, JobContext, Job)> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};

    let env = Env::new().await?;
    let mut tx = env.db.pool.begin().await?;
    let fam = common::family(&mut tx).await?;
    let profile = fam.profile("alex");
    let mut buf = std::io::Cursor::new(Vec::new());
    write_export_to(
        &mut buf,
        &ExportSpec {
            days: 1,
            ..ExportSpec::default()
        },
    )?;
    let bytes = buf.into_inner();
    let sha = env.blobs.put_bytes(BlobOwner::Profile(profile), &bytes)?;
    let mut payload = json!({"household_id": fam.household_id, "profile_id": profile, "blob_sha256": sha});
    if document_backed {
        let doc = create_document(
            &mut tx,
            &NewDocument::upload(
                fam.household_id,
                Some(profile),
                &sha,
                "application/zip",
                bytes.len() as i64,
            ),
        )
        .await?;
        payload["document_id"] = json!(doc.id);
    }
    let kind = "import.apple_health";
    let id = enqueue(
        &mut tx,
        kind,
        &payload,
        EnqueueOptions {
            max_attempts: 1,
            ..Default::default()
        },
    )
    .await?
    .expect("queued import");
    tx.commit().await?;
    let settings = Arc::new(env.db.settings(env.dir.path())?);
    let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
    let job = ownhealth_core::jobs::claim(&env.db.pool, "core", &ctx.worker_id, Some(&[kind.into()]))
        .await?
        .expect("claimed import");
    assert_eq!(job.id, id);
    assert_eq!(job.attempts, job.max_attempts);
    sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
        .bind(id)
        .execute(&env.db.pool)
        .await?;
    Ok((env, ctx, job))
}

#[tokio::test]
async fn document_backed_apple_health_import_leaves_a_receipt_for_the_reaper() -> R {
    let (env, ctx, job) = apple_health_export_on_final_attempt(true).await?;
    let id = job.id;
    let receipt = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx, job)
        .await?
        .expect("import receipt");
    assert!(
        receipt["accepted"].as_i64().is_some_and(|accepted| accepted > 0),
        "{receipt}"
    );
    assert_eq!(ownhealth_core::jobs::reap_expired(&env.db.pool).await?, 1);
    let (state, saved): (String, Option<Value>) = sqlx::query_as("select state, result from job where id = $1")
        .bind(id)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(state, "done");
    assert_eq!(saved, Some(receipt));
    Ok(())
}

#[tokio::test]
async fn apple_health_partition_wait_refunds_an_expired_final_attempt_before_reaping() -> R {
    let (env, ctx, job) = apple_health_export_on_final_attempt(false).await?;
    sqlx::query("alter table wearable_sample add constraint wearable_sample_hist_bound check (false) not valid")
        .execute(&env.db.pool)
        .await?;
    let id = job.id;
    let wait = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx, job)
        .await
        .expect_err("partition blocks wearable samples");
    assert_eq!(wait.type_name, "PartitionPendingError");
    assert!(wait.waits);
    assert_eq!(ownhealth_core::jobs::reap_expired(&env.db.pool).await?, 0);
    let (state, attempts, last_error): (String, i32, String) =
        sqlx::query_as("select state, attempts, last_error from job where id = $1")
            .bind(id)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!((state.as_str(), attempts), ("queued", 0));
    assert!(last_error.starts_with("PartitionPendingError:"), "{last_error}");
    Ok(())
}

/// A blob-backed FHIR job takes the household's history head before the profile (#305 review
/// round 4): while a family write holds the head, the job waits holding nothing, so the writer can
/// still lock the profile. A job that locked the profile first would deadlock against it.
#[tokio::test]
async fn a_blob_fhir_job_takes_the_history_head_before_the_profile() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::family;

    let env = Env::new().await?;
    let mut tx = env.db.pool.begin().await?;
    let fam = common::family(&mut tx).await?;
    tx.commit().await?;
    let alex = fam.profile("alex");
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"resource": {"resourceType": "Patient", "id": "subject", "name": [{"text": "Synthetic Person"}]}},
        {"resource": {"resourceType": "FamilyMemberHistory", "id": "r", "status": "completed",
            "patient": {"reference": "Patient/subject"}, "name": "Synthetic Relative",
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]}}}]});
    let bytes = serde_json::to_vec(&bundle)?;
    let sha = env.blobs.put_bytes(BlobOwner::Profile(alex), &bytes)?;
    let settings = Arc::new(env.db.settings(env.dir.path())?);
    let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
    let fhir_job = job(json!({
        "household_id": fam.household_id.to_string(),
        "profile_id": alex.to_string(),
        "blob_sha256": sha,
        "filename": "relatives.json",
    }));

    let mut holder = env.db.pool.begin().await?;
    family::shared::lock_history(&mut holder, fam.household_id).await?;
    let job_task = tokio::spawn(async move { import_fhir_job(ctx, fhir_job).await });
    wait_for_blocked_lock(&env.db.pool).await?;
    let free = sqlx::query("select 1 from profile where id = $1 for update nowait")
        .bind(alex)
        .execute(&mut *holder)
        .await;
    assert!(free.is_ok(), "the waiting job holds the profile: {free:?}");
    holder.rollback().await?;
    let res = job_task.await?;
    assert!(res.is_ok(), "{res:?}");
    Ok(())
}

/// The debug-build order check (#305 review round 4): a transaction that locked a profile and then
/// asks for a household's history head fails at once, so a path that takes them in the wrong order
/// fails its tests instead of deadlocking in production. Taking the head first passes. A release
/// build never marks a profile lock, so only a debug build checks the wrong order; the right order
/// is checked in both.
#[tokio::test]
async fn the_history_head_after_a_profile_lock_fails_in_a_debug_build() -> R {
    use ownhealth_core::family::shared;

    let env = Env::new().await?;
    let mut tx = env.db.pool.begin().await?;
    let fam = common::family(&mut tx).await?;
    tx.commit().await?;
    let alex = fam.profile("alex");

    #[cfg(debug_assertions)]
    {
        let mut wrong = env.db.pool.begin().await?;
        ownhealth_core::access::lock_profile_for_update(&mut wrong, alex).await?;
        let got = shared::lock_history(&mut wrong, fam.household_id).await;
        assert!(
            got.as_ref().is_err_and(|e| e.to_string().contains("lock order")),
            "{got:?}"
        );
        wrong.rollback().await?;
    }

    let mut right = env.db.pool.begin().await?;
    shared::lock_history(&mut right, fam.household_id).await?;
    ownhealth_core::access::lock_profile_for_update(&mut right, alex).await?;
    // the head again, as an import that re-takes it does, passes too
    shared::lock_history(&mut right, fam.household_id).await?;
    right.rollback().await?;
    Ok(())
}

/// How long the tests below wait for something that must happen.
const LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// The backend that waits for a lock which backend `holder` holds, once there is one.
async fn waiter_of(pool: &sqlx::PgPool, holder: i32) -> anyhow::Result<i32> {
    tokio::time::timeout(LIMIT, async {
        loop {
            let waiter: Option<i32> = sqlx::query_scalar(
                "select pid from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)) limit 1",
            )
            .bind(holder)
            .fetch_optional(pool)
            .await?;
            if let Some(pid) = waiter {
                return Ok(pid);
            }
        }
    })
    .await?
}

async fn job_row_is_free(pool: &sqlx::PgPool, id: i64) -> anyhow::Result<bool> {
    let free: Option<i64> = sqlx::query_scalar("select id from job where id = $1 for update skip locked")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(free.is_some())
}

/// Runs pass after pass of the reaper until job `id` has ended. A pass waits only a moment for a document that somebody
/// holds and leaves the job to the next one, so while the document is held, nearly always one of them waits for it.
async fn reap_until_ended(pool: &sqlx::PgPool, id: i64) -> R {
    loop {
        reap_expired(pool).await?;
        let ended: bool = sqlx::query_scalar("select state in ('done', 'dead') from job where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?;
        if ended {
            return Ok(());
        }
    }
}

/// The last attempt of an import of a document that is on file already, claimed and not yet run.
struct LastAttempt {
    env: Env,
    ctx: JobContext,
    job: Job,
    doc: uuid::Uuid,
}

impl LastAttempt {
    async fn new(kind: &str, bytes: &[u8]) -> anyhow::Result<LastAttempt> {
        let env = Env::new().await?;
        let pool = &env.db.pool;
        let mut tx = pool.begin().await?;
        let fam = common::family(&mut tx).await?;
        tx.commit().await?;
        let settings = Arc::new(env.db.settings(env.dir.path())?);
        let ctx = JobContext::new(pool.clone(), settings, env.blobs.clone());
        let (mime, channel) = if kind == ownhealth_ingest_structured::ccda::JOB {
            (ownhealth_ingest_structured::ccda::MIME, "ccda")
        } else {
            ("application/fhir+json", "fhir")
        };
        let queued = record_job(&env, &fam, kind, bytes).await?;
        let mut tx = pool.begin().await?;
        let doc = ownhealth_ingest_structured::jobs::document_for(&mut tx, &env.blobs, &queued.payload, mime, channel)
            .await?;
        sqlx::query(
            "update job set max_attempts = 1, payload = payload || jsonb_build_object('document_id', $2::text) \
             where id = $1",
        )
        .bind(queued.id)
        .bind(doc.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let job = claim(pool, "core", &ctx.worker_id, Some(&[kind.into()]))
            .await?
            .expect("claimed import");
        assert_eq!((job.id, job.attempts), (queued.id, job.max_attempts), "{kind}");
        Ok(LastAttempt { env, ctx, job, doc })
    }

    /// The lease of the import runs out while it holds its document, and the reaper ends the job. The import stops at
    /// its first note on the document, and goes on once the reaper is seen to wait for it. Says whether the job's row
    /// was free then, for the import saves its answer there.
    async fn outlive_the_lease(&self) -> anyhow::Result<bool> {
        let pool = &self.env.db.pool;
        sqlx::raw_sql(
            "create function hold_import() returns trigger language plpgsql as $$ begin \
               perform pg_advisory_xact_lock(7001); return new; end $$; \
             create trigger hold_import before update on document for each row execute function hold_import()",
        )
        .execute(pool)
        .await?;
        let mut gate = pool.begin().await?;
        sqlx::query("select pg_advisory_xact_lock(7001)")
            .execute(&mut *gate)
            .await?;
        let holder = common::backend(&mut gate).await?;
        let (ctx, job) = (self.ctx.clone(), self.job.clone());
        let importing = tokio::spawn(async move { run_record_job(&ctx, &job).await });
        let import = waiter_of(pool, holder).await?;
        sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
            .bind(self.job.id)
            .execute(pool)
            .await?;
        let (reaper, id) = (pool.clone(), self.job.id);
        let reaping = tokio::spawn(async move { reap_until_ended(&reaper, id).await });
        waiter_of(pool, import).await?;
        let free = job_row_is_free(pool, self.job.id).await?;
        gate.commit().await?;
        let answer = tokio::time::timeout(LIMIT, importing).await??;
        tokio::time::timeout(LIMIT, reaping).await???;
        // while the reaper kept the row, the two waited for each other and the database ended one of them
        if free {
            assert_eq!(job_result(pool, &self.job).await?, answer?);
        }
        Ok(free)
    }

    /// The state of the job, and how many times somebody was told that an import failed.
    async fn end(&self) -> anyhow::Result<(String, i64)> {
        Ok(sqlx::query_as(
            "select state, (select count(*) from review_item where kind = 'job_failed') from job where id = $1",
        )
        .bind(self.job.id)
        .fetch_one(&self.env.db.pool)
        .await?)
    }
}

/// The reaper waits for the document of an import whose lease is over, and that import saves its answer on its job
/// before it lets the document go. So the reaper must not hold the job's row while it waits.
#[tokio::test]
async fn the_reaper_holds_no_job_that_a_late_import_still_writes_to() -> R {
    for (kind, bytes) in record_files() {
        let late = LastAttempt::new(kind, bytes).await?;
        assert!(late.outlive_the_lease().await?, "{kind}: the reaper held the job's row");
    }
    Ok(())
}

/// That import is saved, so its job is done and nobody is told that it failed.
#[tokio::test]
async fn a_late_import_that_was_saved_is_not_reported_as_failed() -> R {
    for (kind, bytes) in record_files() {
        let late = LastAttempt::new(kind, bytes).await?;
        late.outlive_the_lease().await?;
        let answer = job_result(&late.env.db.pool, &late.job).await?;
        assert_eq!(answer["document_id"], late.doc.to_string(), "{kind}: not saved");
        assert_eq!(late.end().await?, ("done".into(), 0), "{kind}");
    }
    Ok(())
}

/// A worker that reports its failure waits for the document in the same way, and only a moment. The passes after it do
/// so too while somebody else holds the document, and the first one that gets it files the item.
#[tokio::test]
async fn a_failing_worker_holds_no_job_while_it_waits_for_the_document() -> R {
    for (kind, bytes) in record_files() {
        let last = LastAttempt::new(kind, bytes).await?;
        let pool = &last.env.db.pool;
        let mut other = pool.begin().await?;
        ownhealth_ingest_structured::jobs::lock_profile_then_document(&mut other, last.doc, None).await?;
        let holder = common::backend(&mut other).await?;
        let (workers, job, worker) = (pool.clone(), last.job.clone(), last.ctx.worker_id.clone());
        let ending = tokio::spawn(async move {
            let why = JobError::permanent("the stored file is damaged");
            fail(&workers, &job, &why, &worker).await?;
            reap_until_ended(&workers, job.id).await
        });
        waiter_of(pool, holder).await?;
        assert!(
            job_row_is_free(pool, last.job.id).await?,
            "{kind}: the worker held the job's row"
        );
        assert_eq!(
            last.end().await?,
            ("failed".into(), 0),
            "{kind}: recorded before the wait"
        );
        other.rollback().await?;
        tokio::time::timeout(LIMIT, ending).await???;
        assert_eq!(last.end().await?, ("dead".into(), 1), "{kind}");
    }
    Ok(())
}

/// The lease of an import ends before it reaches its document, and somebody is told that the import failed. When its
/// worker goes on after that, it saves nothing: the document stays without its import, and the job and its one item
/// stay as they are. The same when the job still owes the removal of its file and is only `failed`.
#[tokio::test]
async fn an_import_that_was_reported_as_failed_saves_nothing_afterwards() -> R {
    for (kind, bytes) in record_files() {
        for owes_a_removal in [false, true] {
            let case = format!("{kind}, owes a removal {owes_a_removal}");
            let late = LastAttempt::new(kind, bytes).await?;
            let pool = &late.env.db.pool;
            if owes_a_removal {
                sqlx::raw_sql(
                    "create function no_removal() returns trigger language plpgsql as $$ begin \
                       if new.kind = 'blobs.remove_upload' then raise exception 'no removal now'; end if; \
                       return new; end $$; \
                     create trigger no_removal before insert on job for each row execute function no_removal()",
                )
                .execute(pool)
                .await?;
            }
            sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
                .bind(late.job.id)
                .execute(pool)
                .await?;
            reap_expired(pool).await?;
            let told = (if owes_a_removal { "failed" } else { "dead" }.to_string(), 1);
            assert_eq!(late.end().await?, told, "{case}: before the import");

            let answer = run_record_job(&late.ctx, &late.job).await;
            let saved: bool = sqlx::query_scalar("select flags ? 'import' from document where id = $1")
                .bind(late.doc)
                .fetch_one(pool)
                .await?;
            assert!(!saved, "{case}: saved after somebody was told that it failed");
            let error = answer.expect_err("the import answers with an error").to_string();
            assert!(error.contains("reported as failed"), "{case}: {error}");
            let unanswered: bool = sqlx::query_scalar("select result is null from job where id = $1")
                .bind(late.job.id)
                .fetch_one(pool)
                .await?;
            assert!(unanswered, "{case}: an answer on a job that was reported as failed");

            // its worker reports that error on a job that is no longer its own
            let why = JobError::retry(error);
            fail(pool, &late.job, &why, &late.ctx.worker_id).await?;
            assert_eq!(late.end().await?, told, "{case}: after the import");
            if owes_a_removal {
                sqlx::raw_sql("drop trigger no_removal on job").execute(pool).await?;
                reap_expired(pool).await?;
                assert_eq!(late.end().await?, ("dead".into(), 1), "{case}: the removal is queued");
            }
        }
    }
    Ok(())
}
