//! A structured-import job whose file is not stored fails for good (`tests/test_jobs.py`
//! `test_a_structured_import_with_no_stored_blob_fails_for_good`).

mod common;

use std::sync::Arc;

use common::{Env, R};
use ownhealth_core::jobs::{EnqueueOptions, Job, JobContext, enqueue};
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
async fn blob_backed_apple_health_retry_returns_stored_summary_without_parsing() -> R {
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
        .bind(stored)
        .execute(&mut *c)
        .await?;
    drop(c);
    job.attempts = 2;
    let out = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx, job)
        .await
        .expect("retry with stored summary must return it without parsing the archive")
        .expect("summary value");
    assert_eq!(out["accepted"], 7);
    assert_eq!(out["skipped"], 1);
    assert_eq!(out["document_id"], doc.id.to_string());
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
    sqlx::query("update job set result = $2 where id = $1")
        .bind(old_job.id)
        .bind(old_result)
        .execute(&mut *c)
        .await?;
    drop(c);
    old_job.attempts = 2;
    let err = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx, old_job)
        .await
        .expect_err("old job retry must not return a replacement document's stored summary");
    assert!(err.permanent, "expected permanent parse failure, got {err:?}");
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
    assert_eq!(second["document_id"], first["document_id"]);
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
