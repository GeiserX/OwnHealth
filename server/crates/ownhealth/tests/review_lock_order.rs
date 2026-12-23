//! Exercise the production entry points against a real profile delete or genome retraction.
//! Each race advances only after PostgreSQL reports the expected blocking backend.

use std::time::Duration;

use anyhow::{Context, Result};
use ownhealth_core::access::Principal;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::documents::{self, NewDocument};
use ownhealth_core::jobs::JobContext;
use ownhealth_core::lock_set;
use ownhealth_core::provenance::{SrcIn, create_src};
use ownhealth_core::review::{ReviewItemIn, create_item};
use ownhealth_core::sources::{NewSource, create_source, delete_source};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{clinvar, synthetic};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

struct Fixture {
    db: TestDb,
    dir: tempfile::TempDir,
    family: Family,
    jobs: JobContext,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let mut db = TestDb::new().await?;
        // Every connection of these tests gives up on a lock after 20 s (55P03). A regression that makes
        // a transaction wait behind one that waits for the test fails then, never hangs the run.
        // Safe to format: the name is this test's own database, its quotes doubled, in an identifier
        // position a bind parameter cannot fill.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "alter database \"{}\" set lock_timeout = '20s'",
            db.name.replace('"', "\"\"")
        )))
        .execute(&db.pool)
        .await?;
        db.pool.close().await;
        db.pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(10)
            .connect(&db.url)
            .await?;
        let dir = tempfile::tempdir()?;
        let settings = db.settings(dir.path())?;
        let blobs = BlobStore::for_settings(&settings)?;
        let mut conn = db.pool.acquire().await?;
        let family = create_rivera_family(&mut conn, "Rivera").await?;
        let jobs = JobContext::new(db.pool.clone(), settings.into(), blobs);
        Ok(Self { db, dir, family, jobs })
    }

    fn profile(&self) -> Uuid {
        self.family.profile("alex")
    }

    async fn document(&self) -> Result<Uuid> {
        let mut conn = self.db.pool.acquire().await?;
        let sha = "ab".repeat(32);
        let document = NewDocument::upload(
            self.family.household_id,
            Some(self.profile()),
            &sha,
            "application/pdf",
            0,
        );
        Ok(documents::create_document(&mut conn, &document).await?.id)
    }

    async fn genome(&self, facts: &Value) -> Result<Uuid> {
        let mut conn = self.db.pool.acquire().await?;
        let (document, _) = synthetic::seed_genome(
            &mut conn,
            &self.jobs.blobs,
            self.family.household_id,
            self.profile(),
            facts,
            &[],
            "genome-facts.json",
            None,
        )
        .await?;
        Ok(document)
    }

    async fn deleting(&self) -> Result<(Transaction<'static, Postgres>, i32)> {
        let (mut tx, pid) = transaction(&self.db.pool).await?;
        sqlx::query("select id from profile where id = $1 for update")
            .bind(self.profile())
            .execute(&mut *tx)
            .await?;
        Ok((tx, pid))
    }
}

async fn transaction(pool: &PgPool) -> Result<(Transaction<'static, Postgres>, i32)> {
    let mut tx = pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *tx)
        .await?;
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    Ok((tx, pid))
}

async fn wait_for_lock(pool: &PgPool, blocker: i32) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where datname = current_database()
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .with_context(|| format!("no lock wait behind backend {blocker}"))??;
    Ok(())
}

/// The answer of `call`, run on backend `pid`, or None when the backend waits for a lock before it
/// answers, or gives no answer in 60 s: an ordering check with a hang guard, never a wall-clock budget
/// for "at once". On None the call was dropped while it may still wait in the database.
async fn unless_it_waits<T>(pool: &PgPool, pid: i32, call: impl std::future::Future<Output = T>) -> Result<Option<T>> {
    let waits = async {
        loop {
            let waiting: bool = sqlx::query_scalar("select cardinality(pg_blocking_pids($1)) > 0")
                .bind(pid)
                .fetch_one(pool)
                .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    };
    let raced = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::select! {
            biased;
            answer = call => Ok(Some(answer)),
            seen = waits => seen.map(|()| None),
        }
    })
    .await;
    match raced {
        Ok(answer) => Ok(answer?),
        Err(_) => Ok(None),
    }
}

/// The backend of an open transaction.
async fn backend(tx: &mut Transaction<'static, Postgres>) -> Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await?)
}

/// Wait until a backend that `blocker` blocks waits for the advisory lock of `key`, as `lock_set` takes
/// it (`pg_advisory_xact_lock(hashtextextended(key, 0))`): `pg_locks` shows a 64-bit key as its high
/// half in `classid`, its low half in `objid`, and `objsubid` 1. It names the lock, not only the
/// backend: a wait for another lock that `blocker` also holds does not count.
async fn wait_for_advisory(pool: &PgPool, blocker: i32, key: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_locks l
                 where l.database = (select oid from pg_database where datname = current_database())
                 and l.locktype = 'advisory' and not l.granted and l.objsubid = 1
                 and ((l.classid::bigint << 32) | l.objid::bigint) = hashtextextended($2, 0)
                 and $1 = any(pg_blocking_pids(l.pid)))",
            )
            .bind(blocker)
            .bind(key)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .with_context(|| format!("no wait for the advisory lock {key} behind backend {blocker}"))??;
    Ok(())
}

/// The statement, in lower case, with which backend `waiter` waits for a lock that `blocker` holds.
async fn waiting_query(pool: &PgPool, waiter: i32, blocker: i32) -> Result<String> {
    let query = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let waits: bool = sqlx::query_scalar(
                "select exists (select from pg_stat_activity
                 where pid = $1 and wait_event_type = 'Lock' and $2 = any(pg_blocking_pids(pid)))",
            )
            .bind(waiter)
            .bind(blocker)
            .fetch_one(pool)
            .await?;
            // Read the text after the wait was seen: one read of both can pair the wait with the
            // statement before it, because PostgreSQL copies the text first.
            if waits
                && let Some(query) =
                    sqlx::query_scalar::<_, String>("select lower(ltrim(query)) from pg_stat_activity where pid = $1")
                        .bind(waiter)
                        .fetch_optional(pool)
                        .await?
            {
                return Ok::<_, sqlx::Error>(query);
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .with_context(|| format!("backend {waiter} never waited behind backend {blocker}"))??;
    Ok(query.split_whitespace().collect::<Vec<_>>().join(" "))
}

async fn delete_after_wait(f: &Fixture, mut tx: Transaction<'_, Postgres>, pid: i32) -> Result<()> {
    wait_for_lock(&f.db.pool, pid).await?;
    ownhealth_auth::household::delete_profile(&mut tx, f.profile())
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let left: bool = sqlx::query_scalar("select exists (select 1 from profile where id = $1)")
        .bind(f.profile())
        .fetch_one(&mut *tx)
        .await?;
    anyhow::ensure!(!left, "the profile row is still there after the delete");
    tx.commit().await?;
    Ok(())
}

async fn lock_review_row(tx: &mut Transaction<'_, Postgres>, item: Uuid) -> Result<()> {
    sqlx::query("select id from review_item where id = $1 for update")
        .bind(item)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn alert(f: &Fixture, document: Uuid) -> Result<Uuid> {
    let mut conn = f.db.pool.acquire().await?;
    let event: Uuid = sqlx::query_scalar(
        "insert into genome_event
         (profile_id, dataset_id, variation_id, kind, sensitive, adult_onset, carrier, old, new, release_to, alerted)
         select profile_id, id, 900020, 'upgraded_to_plp', false, false, false, '{}', '{}', '2026-10-12', true
         from genome_dataset where document_id = $1 returning id",
    )
    .bind(document)
    .fetch_one(&mut *conn)
    .await?;
    Ok(create_item(
        &mut conn,
        &ReviewItemIn {
            kind: "genome_reinterpretation".into(),
            profile_id: Some(f.profile()),
            document_id: Some(document),
            ref_table: Some("genome_event".into()),
            ref_id: Some(event),
            ..ReviewItemIn::default()
        },
    )
    .await?)
}

async fn retract(mut tx: Transaction<'_, Postgres>, principal: &Principal, document: Uuid) -> Result<()> {
    ownhealth_api::routes::documents::retract_document(&mut tx, principal, document, "Wrong file")
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn review_lock_order_concurrent_clinvar_handovers() -> Result<()> {
    let f = Fixture::new().await?;
    let mut facts = synthetic::alex_facts();
    let first = f.genome(&facts).await?;
    facts["assay"]["type"] = json!("wes");
    facts["subject"]["sample_id"] = json!("AR-LOCK-WES");
    let second = f.genome(&facts).await?;
    let item = alert(&f, first).await?;
    alert(&f, second).await?;
    let principal = Principal::session(f.family.user("alex"), f.family.household_id);
    let (mut blocker, blocker_pid) = transaction(&f.db.pool).await?;
    lock_review_row(&mut blocker, item).await?;
    let (first_tx, first_pid) = transaction(&f.db.pool).await?;
    let (second_tx, _) = transaction(&f.db.pool).await?;
    let second_retract = async {
        wait_for_lock(&f.db.pool, blocker_pid).await?;
        retract(second_tx, &principal, second).await
    };
    let release = async {
        wait_for_lock(&f.db.pool, first_pid).await?;
        blocker.rollback().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (a, b, released) = tokio::join!(retract(first_tx, &principal, first), second_retract, release);
    released?;
    assert!(a.is_ok() && b.is_ok(), "first: {a:?}; second: {b:?}");
    let open: i64 = sqlx::query_scalar(
        "select count(*) from review_item where kind = 'genome_reinterpretation' and status = 'open'",
    )
    .fetch_one(&f.db.pool)
    .await?;
    assert_eq!(open, 0);
    Ok(())
}

#[tokio::test]
async fn review_lock_order_ocr_job_and_profile_delete() -> Result<()> {
    let f = Fixture::new().await?;
    // An unreadable file takes the same pending-review write path as a failed recognition.
    let document = f.document().await?;
    let (tx, pid) = f.deleting().await?;
    let (ocr, deleted) = tokio::join!(
        ownhealth_ocr::ocr_document(&f.jobs, document, &[1]),
        delete_after_wait(&f, tx, pid),
    );
    deleted.with_context(|| format!("OCR job returned {ocr:?}"))?;
    let error = ocr.expect_err("the document went away while OCR was running");
    assert!(error.permanent && error.message.contains("not found"), "{error:?}");
    Ok(())
}

#[tokio::test]
async fn review_lock_order_clinvar_compare_and_profile_delete() -> Result<()> {
    let f = Fixture::new().await?;
    f.genome(&synthetic::alex_facts()).await?;
    let release = f.dir.path().join("release.vcf");
    let write_release = |date, significance| {
        std::fs::write(
            &release,
            format!(
                "##fileformat=VCFv4.1\n##fileDate={date}\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
         2\t135851076\t900020\tG\tA\t.\t.\tCLNSIG={significance};CLNREVSTAT=criteria_provided,_single_submitter;GENEINFO=LCT:1\n"
            ),
        )
    };
    write_release("20261005", "Benign")?;
    let before = clinvar::diff_release(&f.db.pool, &f.jobs.blobs, &release).await?;
    assert_eq!(before.datasets[0].carried, 1);
    write_release("20261012", "Likely_pathogenic")?;
    let (tx, pid) = f.deleting().await?;
    let (compared, deleted) = tokio::join!(
        clinvar::diff_release(&f.db.pool, &f.jobs.blobs, &release),
        delete_after_wait(&f, tx, pid),
    );
    deleted.with_context(|| format!("ClinVar compare returned {compared:?}"))?;
    assert_eq!(compared?.datasets[0].skipped, Some("no_longer_current"));
    Ok(())
}

#[tokio::test]
async fn review_lock_order_ocr_backfill_and_profile_delete() -> Result<()> {
    let f = Fixture::new().await?;
    let document = f.document().await?;
    let mut conn = f.db.pool.acquire().await?;
    let item = create_item(
        &mut conn,
        &ReviewItemIn {
            kind: "pending_document".into(),
            profile_id: Some(f.profile()),
            document_id: Some(document),
            payload: json!({"why": "no_text_layer", "pages": [1]}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    drop(conn);
    let (mut tx, pid) = f.deleting().await?;
    lock_review_row(&mut tx, item).await?;
    let (backfill, deleted) = tokio::join!(ownhealth_ocr::job::backfill(&f.db.pool), delete_after_wait(&f, tx, pid),);
    deleted.with_context(|| format!("OCR backfill returned {backfill:?}"))?;
    assert_eq!(backfill?, 0);
    Ok(())
}

#[tokio::test]
async fn review_lock_order_source_delete_and_profile_delete() -> Result<()> {
    let f = Fixture::new().await?;
    let mut conn = f.db.pool.acquire().await?;
    let source = create_source(
        &mut conn,
        &NewSource {
            profile_id: Some(f.profile()),
            ..NewSource::new(f.family.household_id, "folder", "Scans")
        },
    )
    .await?;
    let item = create_item(
        &mut conn,
        &ReviewItemIn {
            kind: "source_gap".into(),
            household_id: Some(f.family.household_id),
            profile_id: Some(f.profile()),
            ref_table: Some("source".into()),
            ref_id: Some(source),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    let (mut tx, pid) = f.deleting().await?;
    lock_review_row(&mut tx, item).await?;
    let (removed, deleted) = tokio::join!(delete_source(&mut conn, source), delete_after_wait(&f, tx, pid));
    deleted.with_context(|| format!("source delete returned {removed:?}"))?;
    assert!(!removed?);
    Ok(())
}

/// A personal feed's delivery (a phone's Shortcut, a Nightscout poll) locks its profile before its
/// source row, as profile deletion does, and then files under the profile: `arrive` takes it `FOR
/// SHARE`, and every row it writes locks it by foreign key. A delivery that waited for a deletion finds
/// its inbox gone, instead of the two waiting on each other (40P01).
#[tokio::test]
async fn review_lock_order_personal_feed_delivery_and_profile_delete() -> Result<()> {
    let f = Fixture::new().await?;
    let mut conn = f.db.pool.acquire().await?;
    let source = create_source(
        &mut conn,
        &NewSource {
            profile_id: Some(f.profile()),
            ..NewSource::new(f.family.household_id, "shortcut", "iPhone de Alex")
        },
    )
    .await?;
    let snapshot = ownhealth_core::sources::get_source(&mut conn, source)
        .await?
        .context("the new source")?;
    drop(conn);
    let (tx, pid) = f.deleting().await?;
    let deliver = async {
        let (mut feed, _) = transaction(&f.db.pool).await?;
        ownhealth_core::sources::lock_personal_feed(&mut feed, &snapshot).await?;
        let alive = lock_set::lock_profile(&mut feed, f.profile(), lock_set::RowMode::Share).await?;
        feed.commit().await?;
        anyhow::Ok(alive)
    };
    let (delivered, deleted) = tokio::join!(deliver, delete_after_wait(&f, tx, pid));
    deleted.with_context(|| format!("the delivery returned {delivered:?}"))?;
    let refusal = delivered.expect_err("a delivery went on after its profile was deleted");
    assert!(
        matches!(
            refusal.downcast_ref::<ownhealth_core::Error>(),
            Some(ownhealth_core::Error::Lifecycle(m)) if m == ownhealth_core::sources::STALE_DELIVERY
        ),
        "{refusal:?}"
    );
    Ok(())
}

/// A source's locks keep its profile alive without holding off the profile's ordinary writers. A
/// disconnect holds them through the vendor's revocation request.
#[tokio::test]
async fn review_lock_order_a_locked_source_lets_profile_writers_go_on() -> Result<()> {
    let f = Fixture::new().await?;
    let mut conn = f.db.pool.acquire().await?;
    let source = create_source(
        &mut conn,
        &NewSource {
            profile_id: Some(f.profile()),
            ..NewSource::new(f.family.household_id, "folder", "Scans")
        },
    )
    .await?;
    let (mut held, _) = transaction(&f.db.pool).await?;
    assert!(ownhealth_core::sources::lock_source_for_change(&mut held, source, None).await?);
    let (mut writer, _) = transaction(&f.db.pool).await?;
    sqlx::query("select id from profile where id = $1 for no key update nowait")
        .bind(f.profile())
        .execute(&mut *writer)
        .await
        .context("a profile writer waited for a source lock")?;
    writer.rollback().await?;
    let deleting = sqlx::query("select id from profile where id = $1 for update nowait")
        .bind(f.profile())
        .execute(&mut *conn)
        .await;
    match deleting {
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => {}
        other => anyhow::bail!("profile deletion did not meet the source lock: {other:?}"),
    }
    held.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn review_lock_order_study_restore_and_profile_delete() -> Result<()> {
    let f = Fixture::new().await?;
    // The report is uploaded again on Sam's profile. Its study is on Alex's profile, which is
    // being deleted with the study row already locked.
    let sam = f.family.profile("sam");
    let sha = "ef".repeat(32);
    let mut conn = f.db.pool.acquire().await?;
    let document = documents::create_document(
        &mut conn,
        &NewDocument::upload(f.family.household_id, Some(sam), &sha, "application/pdf", 0),
    )
    .await?
    .id;
    let src = create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(f.profile()),
            ..SrcIn::new("dicom")
        },
    )
    .await?;
    let study: Uuid = sqlx::query_scalar(
        "insert into imaging_study (profile_id, study_instance_uid, report_document_id, status, status_reason, src_id, fhir)
         values ($1, '1.2.3', $2, 'retracted', $3, $4, '{}') returning id",
    )
    .bind(f.profile()).bind(document).bind(documents::RETRACTED_WITH_DOCUMENT).bind(&src)
    .fetch_one(&mut *conn).await?;
    drop(conn);
    let (mut tx, pid) = f.deleting().await?;
    sqlx::query("select id from imaging_study where id = $1 for update")
        .bind(study)
        .execute(&mut *tx)
        .await?;
    let principal = Principal::session(f.family.user("alex"), f.family.household_id);
    // The upload route: lock the profiles its reports link, then restore under those locks.
    let restore = async {
        let mut tx = f.db.pool.begin().await?;
        let (locked, _claim) =
            ownhealth_core::review_locks::lock_upload_profiles(&mut tx, sam, &[sha.as_str()]).await?;
        let complete = ownhealth_api::routes::documents::restore_studies(&mut tx, &principal, document, &locked)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>((locked, complete))
    };
    let (restored, deleted) = tokio::join!(restore, delete_after_wait(&f, tx, pid));
    deleted.with_context(|| format!("study restore returned {restored:?}"))?;
    let (locked, complete) = restored?;
    assert!(complete);
    assert!(!locked.contains(&f.profile()), "{locked:?}");
    let restored: i64 = sqlx::query_scalar("select count(*) from imaging_study where status <> 'retracted'")
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(restored, 0);
    Ok(())
}

/// An upload locks the documents it holds for its files, in one order, before it files or restores
/// any. A retraction of one of them waits for the upload. A second upload of the same reports could
/// otherwise reactivate the retracted one and wait for another the first upload reactivated, while
/// the first waits for it to restore its studies.
#[tokio::test]
async fn review_lock_order_upload_locks_its_documents_before_filing() -> Result<()> {
    use ownhealth_core::documents::{StoredFile, dispatch_classified_upload_in_zone};
    let f = Fixture::new().await?;
    let (active, retracted) = ("a1".repeat(32), "b2".repeat(32));
    let mut conn = f.db.pool.acquire().await?;
    let mut ids = Vec::new();
    for sha in [&active, &retracted] {
        let upload = NewDocument::upload(f.family.household_id, Some(f.profile()), sha, "application/pdf", 0);
        ids.push(documents::create_document(&mut conn, &upload).await?.id);
    }
    sqlx::query("update document set status = 'retracted', status_reason = 'Wrong file' where id = $1")
        .bind(ids[1])
        .execute(&mut *conn)
        .await?;
    drop(conn);
    // The multipart order is not the hash order; the answer keeps the multipart order.
    let stored: Vec<StoredFile> = [&retracted, &active]
        .into_iter()
        .map(|sha| StoredFile {
            filename: format!("{}.pdf", &sha[..2]),
            sha256: sha.clone(),
            size: 0,
        })
        .collect();
    let hashes: Vec<&str> = stored.iter().map(|file| file.sha256.as_str()).collect();
    let principal = Principal::session(f.family.user("alex"), f.family.household_id);
    let (mut upload, upload_pid) = transaction(&f.db.pool).await?;
    let (locked, _claim) =
        ownhealth_core::review_locks::lock_upload_profiles(&mut upload, f.profile(), &hashes).await?;
    // The retraction starts as soon as the upload holds its locks, before dispatch writes anything.
    let retraction = async {
        let (mut tx, _) = transaction(&f.db.pool).await?;
        ownhealth_api::routes::documents::retract_document(&mut tx, &principal, ids[0], "Wrong file")
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let restore = async {
        wait_for_lock(&f.db.pool, upload_pid)
            .await
            .context("the retraction did not wait for the upload's document locks")?;
        // the upload holds the document it restores as well, not only the one the retraction wants
        anyhow::ensure!(
            row_locked(&f.db.pool, ids[1]).await?,
            "the upload did not lock the retracted file's document"
        );
        let filed = dispatch_classified_upload_in_zone(
            &mut upload,
            f.family.household_id,
            f.profile(),
            &stored,
            &["pdf", "pdf"],
            None,
        )
        .await?;
        let order: Vec<&str> = filed["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["sha256"].as_str())
            .collect();
        anyhow::ensure!(order == hashes, "answered in {order:?}");
        for document in [ids[1], ids[0]] {
            let complete =
                ownhealth_api::routes::documents::restore_studies(&mut upload, &principal, document, &locked)
                    .await
                    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            anyhow::ensure!(complete);
        }
        upload.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (retracted, restored) = tokio::join!(retraction, restore);
    restored?;
    retracted?;
    let statuses: Vec<String> =
        sqlx::query_scalar("select status from document where id = any($1) order by id = $2 desc")
            .bind(&ids)
            .bind(ids[0])
            .fetch_all(&f.db.pool)
            .await?;
    assert_eq!(statuses, ["retracted", "active"]);
    Ok(())
}

#[tokio::test]
async fn review_lock_order_document_move_and_approval_of_the_same_bytes() -> Result<()> {
    let f = Fixture::new().await?;
    let sam = f.family.profile("sam");
    let sha = "cd".repeat(32);
    let upload = |profile| NewDocument::upload(f.family.household_id, Some(profile), &sha, "application/pdf", 0);
    let mut conn = f.db.pool.acquire().await?;
    let document = documents::create_document(&mut conn, &upload(sam)).await?.id;
    drop(conn);
    // An approval holds Alex's profile, then Alex's blob lock for these bytes, while it files them.
    let (mut approval, approval_pid) = transaction(&f.db.pool).await?;
    ownhealth_core::lock_set::LockSet::new()
        .profile(f.profile(), ownhealth_core::lock_set::RowMode::Share)
        .blob(f.profile(), &sha, ownhealth_core::lock_set::BlobMode::Exclusive)
        .acquire_unplanned(&mut approval)
        .await?;
    let moving = async {
        let mut tx = f.db.pool.begin().await?;
        let moved = ownhealth_ingest_pdf::assign_document_as_system(
            &mut tx,
            &f.jobs.blobs,
            document,
            f.profile(),
            f.family.user("alex"),
            None,
        )
        .await;
        if moved.is_ok() {
            tx.commit().await?;
        }
        Ok::<_, anyhow::Error>(moved)
    };
    let approving = async {
        wait_for_lock(&f.db.pool, approval_pid).await?;
        // The move waits for the lock. The approval's document for the same bytes goes in now.
        let filed = documents::create_document(&mut approval, &upload(f.profile()))
            .await?
            .id;
        approval.commit().await?;
        Ok::<_, anyhow::Error>(filed)
    };
    let (moved, approved) = tokio::join!(moving, approving);
    let filed = approved.with_context(|| format!("move returned {moved:?}"))?;
    let error = moved?.expect_err("the move found no copy of the bytes on the destination");
    assert!(
        matches!(&error, ownhealth_core::Error::Review(message) if message.contains("already holds")),
        "{error:?}"
    );
    let owners: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as("select id, profile_id from document order by id")
        .fetch_all(&f.db.pool)
        .await?;
    let mut expected = vec![(document, Some(sam)), (filed, Some(f.profile()))];
    expected.sort();
    assert_eq!(owners, expected);
    Ok(())
}

#[tokio::test]
async fn review_lock_order_export_retraction_and_deletion_of_a_moved_child() -> Result<()> {
    let f = Fixture::new().await?;
    let sam = f.family.profile("sam");
    let mut conn = f.db.pool.acquire().await?;
    let export = documents::create_document(
        &mut conn,
        &NewDocument::upload(f.family.household_id, Some(sam), &"a1".repeat(32), "application/zip", 0),
    )
    .await?
    .id;
    // An ECG of the export keeps its parent link after it moved to Alex's profile.
    let ecg = documents::create_document(
        &mut conn,
        &NewDocument::upload(
            f.family.household_id,
            Some(f.profile()),
            &"a2".repeat(32),
            "text/csv",
            0,
        ),
    )
    .await?
    .id;
    sqlx::query("update document set flags = flags || jsonb_build_object('parent_document', $1::text) where id = $2")
        .bind(export.to_string())
        .bind(ecg)
        .execute(&mut *conn)
        .await?;
    drop(conn);
    let (tx, pid) = f.deleting().await?;
    let principal = Principal::session(f.family.user("sam"), f.family.household_id);
    let (retracting, _) = transaction(&f.db.pool).await?;
    let (retracted, deleted) = tokio::join!(retract(retracting, &principal, export), delete_after_wait(&f, tx, pid));
    deleted.with_context(|| format!("export retraction returned {retracted:?}"))?;
    retracted?;
    let status: String = sqlx::query_scalar("select status from document where id = $1")
        .bind(export)
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(status, "retracted");
    Ok(())
}

#[tokio::test]
async fn review_lock_order_ocr_backfill_reads_pages_added_while_it_waited() -> Result<()> {
    let f = Fixture::new().await?;
    let document = f.document().await?;
    let mut conn = f.db.pool.acquire().await?;
    let item = create_item(
        &mut conn,
        &ReviewItemIn {
            kind: "pending_document".into(),
            profile_id: Some(f.profile()),
            document_id: Some(document),
            payload: json!({"why": "no_text_layer", "pages": [1]}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    drop(conn);
    // Another import holds the document while it adds page 2 to the open item.
    let (mut adding, pid) = transaction(&f.db.pool).await?;
    sqlx::query("select id from document where id = $1 for update")
        .bind(document)
        .execute(&mut *adding)
        .await?;
    sqlx::query("update review_item set payload = jsonb_set(payload, '{pages}', '[1, 2]') where id = $1")
        .bind(item)
        .execute(&mut *adding)
        .await?;
    let add = async {
        wait_for_lock(&f.db.pool, pid).await?;
        adding.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (backfill, added) = tokio::join!(ownhealth_ocr::job::backfill(&f.db.pool), add);
    added.with_context(|| format!("OCR backfill returned {backfill:?}"))?;
    assert_eq!(backfill?, 1);
    let pages: Value = sqlx::query_scalar("select payload->'pages' from job where kind = 'ocr.document'")
        .fetch_one(&f.db.pool)
        .await?;
    let status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(item)
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(pages, json!([1, 2]), "page 2 was never queued: item {status}");
    assert_eq!(status, "dismissed", "the item stayed open with both pages queued");
    Ok(())
}

/// A removal of an upload's bytes never waits for a backup: while one copies the files the removal
/// answers at once that it must run again, holds nothing and leaves the file; after the copy it runs.
#[tokio::test]
async fn review_lock_order_upload_removal_never_waits_for_a_backup() -> Result<()> {
    use ownhealth_core::blobs::{BlobOwner, end_copy, hold_for_copy, remove_unheld_upload};
    let f = Fixture::new().await?;
    let profile = f.profile();
    let sha = f.jobs.blobs.put_bytes(
        BlobOwner::Profile(profile),
        b"synthetic upload removed while a backup copies",
    )?;
    let mut backup = f.db.pool.acquire().await?;
    hold_for_copy(&mut backup).await?;
    let mut tx = f.db.pool.begin().await?;
    let pid = backend(&mut tx).await?;
    let removed = unless_it_waits(
        &f.db.pool,
        pid,
        remove_unheld_upload(&mut tx, &f.jobs.blobs, profile, &sha),
    )
    .await?;
    // While the backup and the removal's transaction are both still open, another transaction claims the
    // same copies without waiting: a removal that kept its file claims after it answered would refuse it.
    let mut free = true;
    for owner in [BlobOwner::Profile(profile), BlobOwner::Reference] {
        let mut probe = f.db.pool.begin().await?;
        free &= ownhealth_core::blobs::try_claim_writes(&mut probe, owner, std::slice::from_ref(&sha))
            .await?
            .is_some();
        probe.rollback().await?;
    }
    tx.rollback().await?;
    end_copy(&mut backup).await?;
    assert!(
        free,
        "the removal kept the file's claims after it found the backup copying"
    );
    let removed = removed.context("the removal waited for the backup")??;
    assert_eq!(
        removed,
        ownhealth_core::blobs::Removed::BackupCopying,
        "a removal ran while a backup copied the files"
    );
    assert!(f.jobs.blobs.exists(BlobOwner::Profile(profile), &sha));
    let mut tx = f.db.pool.begin().await?;
    assert_eq!(
        remove_unheld_upload(&mut tx, &f.jobs.blobs, profile, &sha).await?,
        ownhealth_core::blobs::Removed::Done(true)
    );
    tx.commit().await?;
    assert!(!f.jobs.blobs.exists(BlobOwner::Profile(profile), &sha));
    Ok(())
}

/// An upload holds its blob lock exclusively from the start, so a move of a document with the same
/// bytes onto the upload's profile waits for it and then finds the uploaded copy.
#[tokio::test]
async fn review_lock_order_document_move_waits_for_an_upload_of_the_same_bytes() -> Result<()> {
    let f = Fixture::new().await?;
    let sam = f.family.profile("sam");
    let sha = "ce".repeat(32);
    let upload = |profile| NewDocument::upload(f.family.household_id, Some(profile), &sha, "application/pdf", 0);
    let mut conn = f.db.pool.acquire().await?;
    let document = documents::create_document(&mut conn, &upload(sam)).await?.id;
    drop(conn);
    let (mut uploading, upload_pid) = transaction(&f.db.pool).await?;
    let _ = ownhealth_core::review_locks::lock_upload_profiles(&mut uploading, f.profile(), &[&sha]).await?;
    let moving = async {
        let mut tx = f.db.pool.begin().await?;
        let moved = ownhealth_ingest_pdf::assign_document_as_system(
            &mut tx,
            &f.jobs.blobs,
            document,
            f.profile(),
            f.family.user("alex"),
            None,
        )
        .await;
        if moved.is_ok() {
            tx.commit().await?;
        }
        Ok::<_, anyhow::Error>(moved)
    };
    let filing = async {
        wait_for_advisory(&f.db.pool, upload_pid, &lock_set::blob_lock_key(f.profile(), &sha))
            .await
            .context("the move did not wait for the upload's blob lock")?;
        let filed = documents::create_document(&mut uploading, &upload(f.profile()))
            .await?
            .id;
        uploading.commit().await?;
        Ok::<_, anyhow::Error>(filed)
    };
    let (moved, filed) = tokio::join!(moving, filing);
    let filed = filed.with_context(|| format!("move returned {moved:?}"))?;
    let error = moved?.expect_err("the move found no copy of the bytes on the destination");
    assert!(
        matches!(&error, ownhealth_core::Error::Review(message) if message.contains("already holds")),
        "{error:?}"
    );
    let owners: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as("select id, profile_id from document order by id")
        .fetch_all(&f.db.pool)
        .await?;
    let mut expected = vec![(document, Some(sam)), (filed, Some(f.profile()))];
    expected.sort();
    assert_eq!(owners, expected);
    Ok(())
}

async fn export_with_child(f: &Fixture, owner: Uuid, child_owner: Uuid, shas: [&str; 2]) -> Result<(Uuid, Uuid)> {
    let mut conn = f.db.pool.acquire().await?;
    let export = documents::create_document(
        &mut conn,
        &NewDocument::upload(
            f.family.household_id,
            Some(owner),
            &shas[0].repeat(32),
            "application/zip",
            0,
        ),
    )
    .await?
    .id;
    let child = documents::create_document(
        &mut conn,
        &NewDocument::upload(
            f.family.household_id,
            Some(child_owner),
            &shas[1].repeat(32),
            "text/csv",
            0,
        ),
    )
    .await?
    .id;
    sqlx::query("update document set flags = flags || jsonb_build_object('parent_document', $1::text) where id = $2")
        .bind(export.to_string())
        .bind(child)
        .execute(&mut *conn)
        .await?;
    Ok((export, child))
}

async fn gate_row(f: &Fixture, document: Uuid) -> Result<(Transaction<'static, Postgres>, i32)> {
    let (mut gate, pid) = transaction(&f.db.pool).await?;
    sqlx::query("select id from document where id = $1 for update")
        .bind(document)
        .execute(&mut *gate)
        .await?;
    Ok((gate, pid))
}

/// Two exports, each with an ECG that moved to the other's profile, retracted at the same time.
/// Each retraction locks both profiles and both export keys before any document, so neither holds
/// one profile's locks while it waits for the other's.
#[tokio::test]
async fn review_lock_order_crossed_export_retractions() -> Result<()> {
    let f = Fixture::new().await?;
    let (alex, sam) = (f.profile(), f.family.profile("sam"));
    let (first, first_child) = export_with_child(&f, alex, sam, ["c1", "c3"]).await?;
    let (second, second_child) = export_with_child(&f, sam, alex, ["c2", "c4"]).await?;
    // Each file an export of its own kind, so each retraction takes an export key on each profile and
    // no key is shared between the two.
    let kinds = [
        (first, "garmin"),
        (first_child, "strava"),
        (second, "cgm_csv"),
        (second_child, "fitbit_takeout"),
    ];
    for (document, kind) in kinds {
        sqlx::query("update document set flags = flags || jsonb_build_object($2::text, true) where id = $1")
            .bind(document)
            .bind(kind)
            .execute(&f.db.pool)
            .await?;
    }
    // The gate holds the second retraction at the second export's row.
    let (gate, gate_pid) = gate_row(&f, second).await?;
    let (second_tx, second_pid) = transaction(&f.db.pool).await?;
    let (first_tx, _) = transaction(&f.db.pool).await?;
    let alex_user = Principal::session(f.family.user("alex"), f.family.household_id);
    let sam_user = Principal::session(f.family.user("sam"), f.family.household_id);
    let first_run = async {
        wait_for_lock(&f.db.pool, gate_pid).await?;
        retract(first_tx, &alex_user, first).await
    };
    let opening = async {
        wait_for_lock(&f.db.pool, gate_pid).await?;
        let held = async {
            wait_for_lock(&f.db.pool, second_pid)
                .await
                .context("the first retraction did not wait for the second")?;
            // the second retraction holds the export keys of both profiles before it waits for a row
            for (profile, kind) in [(sam, "cgm_csv"), (alex, "fitbit_takeout")] {
                anyhow::ensure!(
                    export_key_held(&f, profile, kind).await?,
                    "the second retraction waits at the gate without the {kind} key of {profile}"
                );
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        gate.rollback().await?;
        held
    };
    let (second_done, first_done, opened) = tokio::join!(retract(second_tx, &sam_user, second), first_run, opening);
    opened?;
    second_done.context("second retraction")?;
    first_done.context("first retraction")?;
    let statuses: Vec<String> = sqlx::query_scalar("select status from document where id = any($1)")
        .bind(vec![first, first_child, second, second_child])
        .fetch_all(&f.db.pool)
        .await?;
    assert_eq!(statuses, ["retracted"; 4]);
    Ok(())
}

/// A child that becomes active while the retraction waits for its locks is found when the
/// retraction reads the export's children again under those locks. The retraction then locks it
/// and its profile too and retracts it, instead of changing a row it never locked.
#[tokio::test]
async fn review_lock_order_export_retraction_takes_a_child_that_became_active_while_it_waited() -> Result<()> {
    let f = Fixture::new().await?;
    let (alex, sam) = (f.profile(), f.family.profile("sam"));
    let (export, child) = export_with_child(&f, sam, sam, ["d1", "d2"]).await?;
    let (_, late) = export_with_child(&f, alex, alex, ["d3", "d4"]).await?;
    sqlx::query(
        "update document set status = 'retracted', status_reason = 'Wrong file',
         flags = flags || jsonb_build_object('parent_document', $1::text) where id = $2",
    )
    .bind(export.to_string())
    .bind(late)
    .execute(&f.db.pool)
    .await?;
    let (mut gate, gate_pid) = gate_row(&f, child).await?;
    let (retracting, retracting_pid) = transaction(&f.db.pool).await?;
    let principal = Principal::session(f.family.user("sam"), f.family.household_id);
    let reactivating = async {
        wait_for_lock(&f.db.pool, gate_pid).await?;
        sqlx::query("update document set status = 'active', status_reason = null where id = $1")
            .bind(late)
            .execute(&mut *gate)
            .await?;
        // A writer of the late child's profile, which the first attempt did not lock: the retry has to
        // wait for it. NOWAIT, so a retraction that held the profile already fails here at once.
        let (mut writer, writer_pid) = transaction(&f.db.pool).await?;
        let locked = sqlx::query("select id from profile where id = $1 for update nowait")
            .bind(alex)
            .execute(&mut *writer)
            .await;
        gate.commit().await?;
        locked.context("the retraction held the late child's profile before it saw the child")?;
        let waited = wait_for_lock(&f.db.pool, writer_pid)
            .await
            .context("the retry did not wait for the late child's profile");
        // Another transaction holds the late child's row before the writer lets the profile go. The
        // retry then has to wait for it in its own row-locking read, before it writes: a retry that left
        // the row out of its locks would wait in the retraction's UPDATE instead. NOWAIT: the row is free
        // while the retraction waits for the profile, and a retraction that took the row first fails the
        // probe at once, never waits behind the writer this task still holds.
        let (mut holder, holder_pid) = transaction(&f.db.pool).await?;
        let held = sqlx::query("select id from document where id = $1 for share nowait")
            .bind(late)
            .execute(&mut *holder)
            .await;
        writer.rollback().await?;
        let waiting = match (waited, held) {
            (Ok(()), Ok(_)) => waiting_query(&f.db.pool, retracting_pid, holder_pid).await,
            (Err(error), _) => Err(error),
            (_, Err(error)) => Err(error.into()),
        };
        holder.rollback().await?;
        let waiting = waiting.context("the retry did not wait for the late child's row")?;
        anyhow::ensure!(
            waiting.starts_with("select") && waiting.contains(" for "),
            "the retry waited for the late child's row in a statement that is no row-locking read: {waiting}"
        );
        Ok::<_, anyhow::Error>(())
    };
    let (retracted, reactivated) = tokio::join!(retract(retracting, &principal, export), reactivating);
    reactivated?;
    retracted?;
    let statuses: Vec<(Uuid, String)> =
        sqlx::query_as("select id, status from document where id = any($1) order by id")
            .bind(vec![export, child, late])
            .fetch_all(&f.db.pool)
            .await?;
    assert_eq!(statuses.len(), 3, "{statuses:?}");
    assert!(statuses.iter().all(|(_, status)| status == "retracted"), "{statuses:?}");
    Ok(())
}

/// How many scans of the owner and digest index this transaction made so far.
async fn digest_index_scans(tx: &mut sqlx::PgConnection) -> Result<i64> {
    Ok(
        sqlx::query_scalar("select pg_stat_get_xact_numscans('document_profile_blob'::regclass)")
            .fetch_one(tx)
            .await?,
    )
}

/// An upload and an export import find the documents they hold for their files through the owner and
/// digest index (`document_profile_blob`), one lookup per file, never by hashing every document of the
/// profile. Sequential scans are off, so a plan that cannot use that index shows on another one.
#[tokio::test]
async fn review_lock_order_file_plans_find_their_documents_by_the_digest_index() -> Result<()> {
    let f = Fixture::new().await?;
    let document = f.document().await?;
    let sha = "ab".repeat(32);
    let mut tx = f.db.pool.begin().await?;
    sqlx::query("set local enable_seqscan = off").execute(&mut *tx).await?;
    let before = digest_index_scans(&mut tx).await?;
    let _ = ownhealth_core::review_locks::lock_upload_profiles(&mut tx, f.profile(), &[&sha]).await?;
    let upload = digest_index_scans(&mut tx).await? - before;
    tx.rollback().await?;
    let mut tx = f.db.pool.begin().await?;
    sqlx::query("set local enable_seqscan = off").execute(&mut *tx).await?;
    let before = digest_index_scans(&mut tx).await?;
    ownhealth_core::review_locks::lock_export_with_files(&mut tx, document, f.profile(), std::slice::from_ref(&sha))
        .await?;
    let export = digest_index_scans(&mut tx).await? - before;
    tx.rollback().await?;
    assert!(
        upload > 0,
        "the upload's document lookup did not use document_profile_blob"
    );
    assert!(
        export > 0,
        "the export's document lookup did not use document_profile_blob"
    );
    // Both plans read through the one lookup, and its plan seeks the index by digest: the digest is in
    // the index condition, not a filter over every document of the owner.
    let mut tx = f.db.pool.begin().await?;
    sqlx::query("set local enable_seqscan = off").execute(&mut *tx).await?;
    let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "explain (format json) {}",
        ownhealth_core::review_locks::DOCUMENTS_FOR_FILES
    )))
    .bind(f.profile())
    .bind(std::slice::from_ref(&sha))
    .fetch_one(&mut *tx)
    .await?;
    tx.rollback().await?;
    let conditions = digest_index_conditions(&plan);
    assert!(
        conditions.iter().any(|condition| condition.contains("blob_sha256")),
        "document_profile_blob is not sought by digest: {conditions:?} in {plan:#}"
    );
    let indexdef: String = sqlx::query_scalar("select pg_get_indexdef('document_profile_blob'::regclass)")
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(
        indexdef,
        "CREATE UNIQUE INDEX document_profile_blob ON public.document USING btree (COALESCE(profile_id, household_id), blob_sha256, ((NOT (doc_type IS DISTINCT FROM 'cycle'::text))))",
        "document_profile_blob must match the exact cycle-family index definition"
    );
    Ok(())
}

/// The index conditions of every scan of `document_profile_blob` in an `EXPLAIN (FORMAT JSON)` plan.
fn digest_index_conditions(plan: &serde_json::Value) -> Vec<String> {
    let mut found = Vec::new();
    let mut nodes = vec![plan];
    while let Some(node) = nodes.pop() {
        match node {
            serde_json::Value::Array(items) => nodes.extend(items),
            serde_json::Value::Object(fields) => {
                if fields.get("Index Name").and_then(|name| name.as_str()) == Some("document_profile_blob") {
                    found.push(
                        fields
                            .get("Index Cond")
                            .and_then(|condition| condition.as_str())
                            .unwrap_or_default()
                            .to_string(),
                    );
                }
                nodes.extend(fields.values());
            }
            _ => {}
        }
    }
    found
}

/// Files of one upload queue their imports in the order they were sent, not in hash order. The queue
/// order is all this promises: workers may still run the jobs in another order.
#[tokio::test]
async fn review_lock_order_upload_queues_imports_in_request_order() -> Result<()> {
    use ownhealth_core::documents::{StoredFile, dispatch_classified_upload_in_zone};
    let f = Fixture::new().await?;
    // The first file sorts after the second by hash.
    let sent = ["f1".repeat(32), "0a".repeat(32)];
    let stored: Vec<StoredFile> = sent
        .iter()
        .map(|sha| StoredFile {
            filename: format!("{}.pdf", &sha[..2]),
            sha256: sha.clone(),
            size: 0,
        })
        .collect();
    let hashes: Vec<&str> = sent.iter().map(String::as_str).collect();
    let mut tx = f.db.pool.begin().await?;
    let _ = ownhealth_core::review_locks::lock_upload_profiles(&mut tx, f.profile(), &hashes).await?;
    dispatch_classified_upload_in_zone(
        &mut tx,
        f.family.household_id,
        f.profile(),
        &stored,
        &["pdf", "pdf"],
        None,
    )
    .await?;
    tx.commit().await?;
    let queued: Vec<String> = sqlx::query_scalar(
        "select encode(d.blob_sha256, 'hex') from job j join document d on d.id = (j.payload->>'document_id')::uuid
         where j.kind = 'import.pdf' order by j.id",
    )
    .fetch_all(&f.db.pool)
    .await?;
    assert_eq!(queued, sent);
    Ok(())
}

/// Whether another transaction holds any lock on the document row: a `FOR UPDATE NOWAIT` read fails at
/// once then.
async fn row_locked(pool: &PgPool, document: Uuid) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let tried = sqlx::query("select id from document where id = $1 for update nowait")
        .bind(document)
        .execute(&mut *tx)
        .await;
    tx.rollback().await?;
    match tried {
        Ok(_) => Ok(false),
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Whether a second transaction can take the export advisory lock of the fixture's profile now, and the
/// blob advisory lock of `sha`: (export, blob). Only a lock timeout shows a held lock; any other error
/// of a probe fails the test.
async fn advisory_free(f: &Fixture, sha: &str) -> Result<(bool, bool)> {
    use ownhealth_core::lock_set::{BlobMode, lock_blob, lock_exports};
    let mut free = [false; 2];
    // Each in a transaction of its own: a bare exclusive file lock is taken alone.
    for (slot, blob) in free.iter_mut().zip([false, true]) {
        let mut other = f.db.pool.begin().await?;
        sqlx::query("set local lock_timeout = '300ms'")
            .execute(&mut *other)
            .await?;
        let took = if blob {
            lock_blob(&mut other, f.profile(), sha, BlobMode::Exclusive).await
        } else {
            lock_exports(&mut other, f.profile(), "cgm_csv").await
        };
        other.rollback().await?;
        *slot = match took {
            Ok(()) => true,
            Err(error) if lock_timed_out(&error) => false,
            Err(error) => return Err(anyhow::anyhow!("a lock probe failed: {error:?}")),
        };
    }
    Ok((free[0], free[1]))
}

/// Whether another transaction holds the export advisory lock of `profile` and `kind`: a probe with a
/// short lock timeout times out then.
async fn export_key_held(f: &Fixture, profile: Uuid, kind: &str) -> Result<bool> {
    let mut other = f.db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '300ms'")
        .execute(&mut *other)
        .await?;
    let took = ownhealth_core::lock_set::lock_exports(&mut other, profile, kind).await;
    other.rollback().await?;
    match took {
        Ok(()) => Ok(false),
        Err(error) if lock_timed_out(&error) => Ok(true),
        Err(error) => Err(anyhow::anyhow!("an export key probe failed: {error:?}")),
    }
}

/// Whether `error` is PostgreSQL's lock timeout (`55P03`).
fn lock_timed_out(error: &ownhealth_core::Error) -> bool {
    matches!(error, ownhealth_core::Error::Db(sqlx::Error::Database(e)) if e.code().as_deref() == Some("55P03"))
}

/// The claim behind a lock plan's retry: a rollback to the attempt's savepoint releases the transaction
/// advisory locks the attempt took, as it releases its row locks, while the outer transaction stays
/// open. A released savepoint keeps them, which shows the probe can tell the two apart.
#[tokio::test]
async fn review_lock_order_a_savepoint_rollback_releases_its_advisory_locks() -> Result<()> {
    use ownhealth_core::lock_set::{BlobMode, lock_blob, lock_exports};
    use sqlx::Connection;
    let f = Fixture::new().await?;
    let sha = "e0".repeat(32);
    let mut outer = f.db.pool.begin().await?;
    let mut attempt = (*outer).begin().await?;
    lock_exports(&mut attempt, f.profile(), "cgm_csv").await?;
    lock_blob(&mut attempt, f.profile(), &sha, BlobMode::Shared).await?;
    attempt.rollback().await?;
    assert_eq!(
        advisory_free(&f, &sha).await?,
        (true, true),
        "a rolled-back savepoint kept an advisory lock (export, blob)"
    );
    let mut attempt = (*outer).begin().await?;
    lock_exports(&mut attempt, f.profile(), "cgm_csv").await?;
    lock_blob(&mut attempt, f.profile(), &sha, BlobMode::Shared).await?;
    attempt.commit().await?;
    assert_eq!(
        advisory_free(&f, &sha).await?,
        (false, false),
        "a released savepoint keeps each of its locks until the transaction ends (export, blob)"
    );
    outer.rollback().await?;
    assert_eq!(
        advisory_free(&f, &sha).await?,
        (true, true),
        "the outer rollback released each lock (export, blob)"
    );
    Ok(())
}

/// A plan whose first locked read grows its set, after both crossing plans took their first locks.
struct Crossing {
    first: ownhealth_core::lock_set::LockSet,
    grown: ownhealth_core::lock_set::LockSet,
    both_locked: std::sync::Arc<tokio::sync::Barrier>,
    attempts: usize,
}

impl ownhealth_core::lock_set::LockPlan for Crossing {
    type Out = usize;

    fn gather<'a>(
        &'a mut self,
        _: &'a mut sqlx::PgConnection,
        held: Option<&'a ownhealth_core::lock_set::Held>,
    ) -> ownhealth_core::lock_set::Gathered<'a, usize> {
        Box::pin(async move {
            if held.is_none() {
                return Ok(Some((self.first.clone(), 0)));
            }
            self.attempts += 1;
            if self.attempts == 1 {
                self.both_locked.wait().await;
            }
            Ok(Some((self.grown.clone(), self.attempts)))
        })
    }

    fn exhausted(&self) -> ownhealth_core::Error {
        ownhealth_core::Error::Lifecycle("the crossing plan kept growing".into())
    }
}

/// Two plans retry at the same time, each after holding the lock the other asks for first: one holds a
/// blob lock (step 3), the other an export lock (step 2). Each retry starts holding nothing, so both
/// take the export, then the blob, and one waits for the other. Had an attempt kept its advisory lock,
/// the two retries would wait for each other and PostgreSQL would abort one.
#[tokio::test]
async fn review_lock_order_crossing_plans_retry_at_the_same_time() -> Result<()> {
    use ownhealth_core::lock_set::{BlobMode, LockSet, lock_planned};
    let f = Fixture::new().await?;
    let sha = "e1".repeat(32);
    let mut blob = LockSet::new();
    blob.profile(f.profile(), ownhealth_core::lock_set::RowMode::Share)
        .blob(f.profile(), &sha, BlobMode::Exclusive);
    let mut export = LockSet::new();
    export.export(f.profile(), "cgm_csv");
    let mut grown = export.clone();
    grown.merge(&blob);
    let both_locked = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let run = |first: LockSet| {
        let (grown, both_locked, pool) = (grown.clone(), both_locked.clone(), f.db.pool.clone());
        async move {
            let (mut tx, _) = transaction(&pool).await?;
            let mut plan = Crossing {
                first,
                grown,
                both_locked,
                attempts: 0,
            };
            let attempts = lock_planned(&mut tx, &mut plan)
                .await
                .map_err(|error| anyhow::anyhow!("{error:?}"))?
                .map(|(attempts, _)| attempts);
            tx.commit().await?;
            Ok::<_, anyhow::Error>(attempts)
        }
    };
    // The first error ends both: a plan that fails before the barrier would leave the other waiting at
    // it. The timeout bounds a wait that never ends.
    let both = async {
        tokio::try_join!(
            async { run(blob.clone()).await.context("the plan that held the blob first") },
            async { run(export.clone()).await.context("the plan that held the export first") },
        )
    };
    let (by_blob, by_export) = tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .context("the crossing plans did not finish")??;
    assert_eq!(by_blob, Some(2));
    assert_eq!(by_export, Some(2));
    Ok(())
}

/// A move stores the document's page image for the destination. It takes that copy's blob lock with
/// the rest of the plan, before the document row: an upload of the same image to the destination holds
/// it exclusively, and the move waits for the upload without holding the row.
#[tokio::test]
async fn review_lock_order_document_move_takes_the_page_image_lock_before_the_row() -> Result<()> {
    use ownhealth_core::blobs::BlobOwner;
    let f = Fixture::new().await?;
    let sam = f.family.profile("sam");
    let pdf = f
        .jobs
        .blobs
        .put_bytes(BlobOwner::Profile(sam), b"%PDF page image move")?;
    let png = f
        .jobs
        .blobs
        .put_bytes(BlobOwner::Profile(sam), b"PNG page of the moved report")?;
    let mut conn = f.db.pool.acquire().await?;
    let document = documents::create_document(
        &mut conn,
        &NewDocument::upload(f.family.household_id, Some(sam), &pdf, "application/pdf", 0),
    )
    .await?
    .id;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, image_blob)
         values ($1, 1, 595, 842, true, decode($2, 'hex'))",
    )
    .bind(document)
    .bind(&png)
    .execute(&mut *conn)
    .await?;
    drop(conn);
    let (mut uploading, upload_pid) = transaction(&f.db.pool).await?;
    let _ = ownhealth_core::review_locks::lock_upload_profiles(&mut uploading, f.profile(), &[&png]).await?;
    let moving = async {
        let mut tx = f.db.pool.begin().await?;
        ownhealth_ingest_pdf::assign_document_as_system(
            &mut tx,
            &f.jobs.blobs,
            document,
            f.profile(),
            f.family.user("alex"),
            None,
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let checking = async {
        wait_for_advisory(&f.db.pool, upload_pid, &lock_set::blob_lock_key(f.profile(), &png))
            .await
            .context("the move did not wait for the blob lock of its page image")?;
        let held = row_locked(&f.db.pool, document).await;
        uploading.rollback().await?;
        anyhow::ensure!(
            !held?,
            "the move held the document row while it waited for the page image's blob lock"
        );
        Ok::<_, anyhow::Error>(())
    };
    let (moved, checked) = tokio::join!(moving, checking);
    checked?;
    moved?;
    let owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(document)
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(owner, Some(f.profile()));
    assert!(f.jobs.blobs.exists(BlobOwner::Profile(f.profile()), &png));
    Ok(())
}

/// The CGM exports of one profile share readings: a retraction of one imports the others again. The
/// retraction locks those peers with the export, in id order, before it writes: a peer whose row is
/// held makes it wait before it locks the export, instead of after it deleted the export's readings.
#[tokio::test]
async fn review_lock_order_export_retraction_locks_its_peer_exports_first() -> Result<()> {
    let f = Fixture::new().await?;
    let mut conn = f.db.pool.acquire().await?;
    let mut exports = Vec::new();
    for sha in ["e4", "e5"] {
        let id = documents::create_document(
            &mut conn,
            &NewDocument::upload(f.family.household_id, Some(f.profile()), &sha.repeat(32), "text/csv", 0),
        )
        .await?
        .id;
        sqlx::query("update document set flags = flags || '{\"cgm_csv\": {}, \"import\": {}}' where id = $1")
            .bind(id)
            .execute(&mut *conn)
            .await?;
        exports.push(id);
    }
    exports.sort();
    // The retracted export sorts after its peer, and holds the readings both files carry.
    let (peer, export) = (exports[0], exports[1]);
    let source: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, 'libreview', 'Libre') returning id",
    )
    .bind(f.profile())
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "insert into wearable_sample (profile_id, metric, t, v, source_id, document_id)
         values ($1, 'glucose_cgm', '2026-11-14 11:00:00+00', 101, $2, $3)",
    )
    .bind(f.profile())
    .bind(source)
    .bind(export)
    .execute(&mut *conn)
    .await?;
    drop(conn);
    let (gate, gate_pid) = gate_row(&f, peer).await?;
    let (retracting, _) = transaction(&f.db.pool).await?;
    let principal = Principal::session(f.family.user("alex"), f.family.household_id);
    let checking = async {
        wait_for_lock(&f.db.pool, gate_pid)
            .await
            .context("the retraction did not wait for its peer export")?;
        let held = row_locked(&f.db.pool, export).await;
        gate.rollback().await?;
        anyhow::ensure!(!held?, "the retraction held the export while it waited for its peer");
        Ok::<_, anyhow::Error>(())
    };
    let (retracted, checked) = tokio::join!(retract(retracting, &principal, export), checking);
    checked?;
    retracted?;
    let queued: i64 = sqlx::query_scalar("select count(*) from job where dedupe_key like '%:reimport:' || $1::text")
        .bind(peer)
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(queued, 1, "the peer export is imported again");
    Ok(())
}

/// An export with `children` active documents it brought in, their hashes from `first` on.
async fn export_with_children(f: &Fixture, children: u8, first: u8) -> Result<Uuid> {
    let mut conn = f.db.pool.acquire().await?;
    let mut export = None;
    for n in 0..=children {
        let sha = format!("{:02x}", first + n).repeat(32);
        let mime = if n == 0 { "application/zip" } else { "text/csv" };
        let document = NewDocument::upload(f.family.household_id, Some(f.profile()), &sha, mime, 0);
        let id = documents::create_document(&mut conn, &document).await?.id;
        match export {
            None => export = Some(id),
            Some(parent) => {
                sqlx::query(
                    "update document set flags = flags || jsonb_build_object('parent_document', $1::text) where id = $2",
                )
                .bind(parent.to_string())
                .bind(id)
                .execute(&mut *conn)
                .await?;
            }
        }
    }
    export.context("no export was created")
}

/// The sequential scans of `document` this transaction ran so far.
async fn document_seq_scans(tx: &mut Transaction<'_, Postgres>) -> Result<i64> {
    Ok(
        sqlx::query_scalar("select seq_scan from pg_stat_xact_user_tables where relname = 'document'")
            .fetch_optional(&mut **tx)
            .await?
            .unwrap_or(0),
    )
}

/// A document change reads the documents its export brought in one level of the tree per query. No
/// index serves the parent flag, so each such query scans `document`: a query per child would scan it
/// once per child. With sequential scans off, a read by id uses the primary key, and the scans left are
/// the parent-flag reads, which must not grow with the children.
#[tokio::test]
async fn review_lock_order_a_change_reads_its_children_one_level_per_scan() -> Result<()> {
    let f = Fixture::new().await?;
    let mut scans = Vec::new();
    for (children, first) in [(1, 0x10), (5, 0x20)] {
        let export = export_with_children(&f, children, first).await?;
        let mut tx = f.db.pool.begin().await?;
        sqlx::query("set local enable_seqscan = off").execute(&mut *tx).await?;
        let before = document_seq_scans(&mut tx).await?;
        ownhealth_core::review_locks::lock_document_for_change(&mut tx, export, None).await?;
        scans.push(document_seq_scans(&mut tx).await? - before);
        tx.rollback().await?;
    }
    assert!(scans[0] > 0, "the parent-flag read scans document: {scans:?}");
    assert_eq!(scans[0], scans[1], "scans of document for 1 and 5 children: {scans:?}");
    Ok(())
}

/// A path that already holds a document and then asks for a profile, which ranks before it, would wait
/// in a cycle with a path that holds the profile and waits for the document. A debug build refuses that
/// second set at once. Here a child becomes active on another profile after a move locked its export,
/// and the move's plan runs a second time, as `assign_document_as_system` did after the routes had locked it.
#[tokio::test]
#[cfg_attr(not(debug_assertions), ignore = "the lock order check runs in debug builds")]
async fn review_lock_order_a_second_plan_after_a_document_lock_refuses_a_lower_lock() -> Result<()> {
    let f = Fixture::new().await?;
    let (sam, lucia) = (f.family.profile("sam"), f.family.profile("lucia"));
    let (export, child) = export_with_child(&f, sam, lucia, ["e6", "e7"]).await?;
    sqlx::query("update document set status = 'retracted', status_reason = 'Wrong file' where id = $1")
        .bind(child)
        .execute(&f.db.pool)
        .await?;
    let mut tx = f.db.pool.begin().await?;
    ownhealth_core::review_locks::lock_document_for_change(&mut tx, export, Some(f.profile())).await?;
    // The child comes back on Lucía's profile, which a profile writer holds.
    reactivate(&f, child).await?;
    let writer = lock_profile_now(&f, lucia).await?;
    let pid = backend(&mut tx).await?;
    let again = unless_it_waits(
        &f.db.pool,
        pid,
        ownhealth_core::review_locks::lock_document_for_change(&mut tx, export, Some(f.profile())),
    )
    .await?
    .context("the second plan waited for Lucía's profile while it held the export's row")?;
    let error = again.expect_err("the second plan asks for a profile after a document");
    assert!(error.to_string().contains("lock order"), "{error:?}");
    writer.rollback().await?;
    tx.rollback().await?;
    Ok(())
}

/// Make a retracted child active again, in a transaction with a lock timeout: if the open transaction of
/// the test holds the child's row, the update fails instead of waiting for it forever.
async fn reactivate(f: &Fixture, document: Uuid) -> Result<()> {
    let mut tx = f.db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '5s'").execute(&mut *tx).await?;
    sqlx::query("update document set status = 'active', status_reason = null where id = $1")
        .bind(document)
        .execute(&mut *tx)
        .await
        .context("the reactivation waited for a lock the open transaction holds")?;
    tx.commit().await?;
    Ok(())
}

/// A profile writer's lock, taken at once or not at all: a profile the open transaction of the test
/// already holds fails the test here instead of hanging it.
async fn lock_profile_now(f: &Fixture, profile: Uuid) -> Result<Transaction<'static, Postgres>> {
    let mut writer = f.db.pool.begin().await?;
    sqlx::query("select id from profile where id = $1 for update nowait")
        .bind(profile)
        .execute(&mut *writer)
        .await
        .context("the profile was locked before the writer came")?;
    Ok(writer)
}

/// A route that locked a move passes its locks to the move. A child that became active since is not in
/// them: the move leaves it as it is and waits for nothing of its profile.
#[tokio::test]
async fn review_lock_order_a_locked_move_takes_no_lock_for_a_child_that_came_later() -> Result<()> {
    use ownhealth_core::review_locks::{document_change_profiles, try_lock_document_change};
    let f = Fixture::new().await?;
    let (sam, lucia) = (f.family.profile("sam"), f.family.profile("lucia"));
    let (export, child) = export_with_child(&f, sam, lucia, ["e8", "e9"]).await?;
    sqlx::query("update document set status = 'retracted', status_reason = 'Wrong file' where id = $1")
        .bind(child)
        .execute(&f.db.pool)
        .await?;
    let mut tx = f.db.pool.begin().await?;
    let modes = document_change_profiles(&mut tx, export, Some(f.profile())).await?;
    let mut profiles = ownhealth_core::lock_set::LockSet::new();
    for (&profile, &mode) in &modes {
        profiles.profile(profile, mode);
    }
    profiles.acquire_unplanned(&mut tx).await?;
    // a zip export can bring in relatives, so its move writes the profile, as the route works out
    let locked = try_lock_document_change(&mut tx, export, Some(sam), true, Some(f.profile()), &modes)
        .await?
        .context("the route's locks fit the move")?;
    reactivate(&f, child).await?;
    let writer = lock_profile_now(&f, lucia).await?;
    let pid = backend(&mut tx).await?;
    unless_it_waits(
        &f.db.pool,
        pid,
        ownhealth_ingest_pdf::assign_locked_document(
            &mut tx,
            &f.jobs.blobs,
            &locked,
            export,
            f.profile(),
            f.family.user("sam"),
            None,
            true,
        ),
    )
    .await?
    .context("the move waited for the late child's profile")??;
    tx.commit().await?;
    writer.rollback().await?;
    let rows: Vec<(Uuid, Option<Uuid>, String)> =
        sqlx::query_as("select id, profile_id, status from document where id = any($1) order by id = $2 desc")
            .bind(vec![export, child])
            .bind(export)
            .fetch_all(&f.db.pool)
            .await?;
    assert_eq!(
        rows,
        [
            (export, Some(f.profile()), "active".to_string()),
            (child, Some(lucia), "active".to_string())
        ]
    );
    Ok(())
}

/// A lock set taken outside a transaction would hold its row locks for one statement and its advisory
/// locks for none, and a plan's attempt would commit its own locks away: the primitive refuses both. A
/// second connection then takes the same locks at once, which shows nothing was left held.
#[tokio::test]
async fn review_lock_order_locks_outside_a_transaction_are_refused() -> Result<()> {
    let f = Fixture::new().await?;
    let sha = "e9".repeat(32);
    let mut conn = f.db.pool.acquire().await?;
    let mut set = ownhealth_core::lock_set::LockSet::new();
    set.export(f.profile(), "cgm_csv");
    let error = set
        .acquire_unplanned(&mut conn)
        .await
        .expect_err("no transaction holds the locks");
    assert!(error.to_string().contains("transaction"), "{error:?}");
    let error = ownhealth_core::lock_set::lock_blob(
        &mut conn,
        f.profile(),
        &sha,
        ownhealth_core::lock_set::BlobMode::Exclusive,
    )
    .await
    .expect_err("no transaction holds a helper's lock");
    assert!(error.to_string().contains("transaction"), "{error:?}");
    let error = ownhealth_core::review_locks::lock_upload_profiles(&mut conn, f.profile(), &[&sha])
        .await
        .expect_err("no transaction holds the plan's locks");
    assert!(error.to_string().contains("transaction"), "{error:?}");
    assert_eq!(
        advisory_free(&f, &sha).await?,
        (true, true),
        "a refused call left a lock held (export, blob)"
    );
    Ok(())
}

/// The order check covers single helper locks too: a file lock asked after a document row in the same
/// transaction is refused at once in a debug build, the class of an import that files a document it did
/// not plan while it holds its export. A lock held already passes, and the refusal leaves the
/// transaction usable after a rollback to its savepoint.
#[tokio::test]
#[cfg_attr(not(debug_assertions), ignore = "the lock order check runs in debug builds")]
async fn review_lock_order_a_helper_lock_after_a_document_lock_is_refused() -> Result<()> {
    use ownhealth_core::lock_set::{BlobMode, LockSet, RowMode, lock_blob};
    use sqlx::Connection;
    let f = Fixture::new().await?;
    let document = f.document().await?;
    let held = "ab".repeat(32);
    let fresh = "e8".repeat(32);
    let mut tx = f.db.pool.begin().await?;
    LockSet::new()
        .profile(f.profile(), RowMode::Share)
        .blob(f.profile(), &held, BlobMode::Shared)
        .document(document, RowMode::Update)
        .acquire_unplanned(&mut tx)
        .await?;
    lock_blob(&mut tx, f.profile(), &held, BlobMode::Shared)
        .await
        .context("a file lock the transaction holds already")?;
    let mut attempt = (*tx).begin().await?;
    let refused = lock_blob(&mut attempt, f.profile(), &fresh, BlobMode::Shared).await;
    attempt.rollback().await?;
    let error = refused.expect_err("a file lock after a document row must be refused");
    assert!(
        matches!(&error, ownhealth_core::Error::Lock(m) if m.contains("lock order: blob")),
        "{error:?}"
    );
    tx.rollback().await?;
    // The profile gate: under the profile `FOR NO KEY UPDATE`, as an import job holds it, the same file
    // lock passes, since no exclusive file lock of that profile can be held meanwhile.
    let mut tx = f.db.pool.begin().await?;
    LockSet::new()
        .profile(f.profile(), RowMode::NoKeyUpdate)
        .document(document, RowMode::Update)
        .acquire_unplanned(&mut tx)
        .await?;
    lock_blob(&mut tx, f.profile(), &fresh, BlobMode::Shared)
        .await
        .context("a file lock behind the profile gate")?;
    tx.rollback().await?;
    // The gate holds because an exclusive file lock is gated by its profile row or bare and alone: a
    // removal's lock with only the copy lock before it passes, and nothing may follow it ...
    let mut tx = f.db.pool.begin().await?;
    let claimed = ownhealth_core::blobs::claim(
        &mut tx,
        ownhealth_core::blobs::BlobOwner::Profile(f.profile()),
        &fresh,
        ownhealth_core::blobs::ClaimMode::Remove,
    )
    .await?;
    assert!(
        matches!(claimed, ownhealth_core::blobs::Claimed::Remove(_)),
        "{claimed:?}"
    );
    let mut attempt = (*tx).begin().await?;
    let refused = ownhealth_core::lock_set::lock_profile(&mut attempt, f.profile(), RowMode::KeyShare).await;
    attempt.rollback().await?;
    let error = refused.expect_err("a lock after a bare exclusive file lock must be refused");
    assert!(
        matches!(&error, ownhealth_core::Error::Lock(m) if m.contains("taken exclusively without its profile row")),
        "{error:?}"
    );
    tx.rollback().await?;
    // ... and one under a profile row weaker than share mode is neither gated nor alone.
    let mut tx = f.db.pool.begin().await?;
    ownhealth_core::lock_set::lock_profile(&mut tx, f.profile(), RowMode::KeyShare).await?;
    let refused = lock_blob(&mut tx, f.profile(), &fresh, BlobMode::Exclusive).await;
    let error = refused.expect_err("an exclusive file lock under a key-share profile must be refused");
    assert!(
        matches!(&error, ownhealth_core::Error::Lock(m) if m.contains("exclusively without its profile row while")),
        "{error:?}"
    );
    tx.rollback().await?;
    Ok(())
}

/// Only a document row that a lock statement found is on record as held. A document that does not
/// exist holds nothing, so a file lock after it is not refused; one that exists still closes the order.
#[tokio::test]
#[cfg_attr(not(debug_assertions), ignore = "the lock order check runs in debug builds")]
async fn review_lock_order_records_only_the_rows_it_locked() -> Result<()> {
    use ownhealth_core::lock_set::{BlobMode, LockSet, RowMode, lock_blob};
    use sqlx::Connection;
    let f = Fixture::new().await?;
    let mut tx = f.db.pool.begin().await?;
    LockSet::new()
        .document(Uuid::new_v4(), RowMode::Update)
        .acquire_unplanned(&mut tx)
        .await?;
    lock_blob(&mut tx, f.profile(), &"ea".repeat(32), BlobMode::Shared)
        .await
        .context("a file lock after a document that does not exist")?;
    let document = f.document().await?;
    LockSet::new()
        .document(document, RowMode::Update)
        .acquire_unplanned(&mut tx)
        .await?;
    let mut attempt = (*tx).begin().await?;
    let refused = lock_blob(&mut attempt, f.profile(), &"eb".repeat(32), BlobMode::Shared).await;
    attempt.rollback().await?;
    let error = refused.expect_err("a file lock after a document row must be refused");
    assert!(
        matches!(&error, ownhealth_core::Error::Lock(m) if m.contains("lock order: blob")),
        "{error:?}"
    );
    tx.rollback().await?;
    Ok(())
}

/// The copy lock is checked against the order before it waits: a removal asked after a document row is
/// refused at once, even while a backup copies the files, and never waits for that backup while it holds
/// the row.
#[tokio::test]
#[cfg_attr(not(debug_assertions), ignore = "the lock order check runs in debug builds")]
async fn review_lock_order_a_copy_lock_after_a_document_lock_is_refused_before_it_waits() -> Result<()> {
    use ownhealth_core::blobs::{end_copy, hold_for_copy, wait_for_copy};
    use ownhealth_core::lock_set::{LockSet, RowMode};
    use sqlx::Connection;
    let f = Fixture::new().await?;
    let document = f.document().await?;
    let mut backup = f.db.pool.acquire().await?;
    hold_for_copy(&mut backup).await?;
    let mut tx = f.db.pool.begin().await?;
    LockSet::new()
        .document(document, RowMode::Update)
        .acquire_unplanned(&mut tx)
        .await?;
    let pid = backend(&mut tx).await?;
    let mut attempt = (*tx).begin().await?;
    let asked = unless_it_waits(&f.db.pool, pid, wait_for_copy(&mut attempt)).await?;
    let refused = match asked {
        Some(refused) => {
            attempt.rollback().await?;
            refused
        }
        None => {
            // the backup lets go first, so the abandoned wait ends and the rollback can run
            end_copy(&mut backup).await?;
            drop(attempt);
            tx.rollback().await.ok();
            anyhow::bail!("the copy lock waited for the backup while the transaction held a document row");
        }
    };
    tx.rollback().await?;
    end_copy(&mut backup).await?;
    let error = refused.expect_err("a copy lock after a document row must be refused");
    assert!(
        error
            .to_string()
            .contains("lock order: a copy lock that waits for a backup"),
        "{error:?}"
    );
    Ok(())
}

/// A plan that returns its set with no change.
struct Fixed(ownhealth_core::lock_set::LockSet);

impl ownhealth_core::lock_set::LockPlan for Fixed {
    type Out = ();

    fn gather<'a>(
        &'a mut self,
        _: &'a mut sqlx::PgConnection,
        _: Option<&'a ownhealth_core::lock_set::Held>,
    ) -> ownhealth_core::lock_set::Gathered<'a, ()> {
        Box::pin(async move { Ok(Some((self.0.clone(), ()))) })
    }

    fn exhausted(&self) -> ownhealth_core::Error {
        ownhealth_core::Error::Lifecycle("the fixed plan changed".into())
    }
}

/// A plan whose copy lock is refused while a backup copies stops at that lock and takes nothing after
/// it, so its read cannot cover it: the plan fails, and the document row it named is not locked.
#[tokio::test]
async fn review_lock_order_a_plan_whose_copy_lock_is_refused_fails() -> Result<()> {
    use ownhealth_core::blobs::{end_copy, hold_for_copy};
    use ownhealth_core::lock_set::{CopyLock, LockSet, RowMode, lock_planned};
    let f = Fixture::new().await?;
    let document = f.document().await?;
    let mut backup = f.db.pool.acquire().await?;
    hold_for_copy(&mut backup).await?;
    let mut set = LockSet::new();
    set.copy(CopyLock::Try).document(document, RowMode::Update);
    let mut tx = f.db.pool.begin().await?;
    let pid = backend(&mut tx).await?;
    let planned = match unless_it_waits(&f.db.pool, pid, lock_planned(&mut tx, &mut Fixed(set.clone()))).await? {
        Some(planned) => planned,
        None => {
            // the backup lets go first, so the abandoned wait ends and the rollback can run
            end_copy(&mut backup).await?;
            tx.rollback().await.ok();
            anyhow::bail!("the plan waited for the backup instead of refusing its copy lock");
        }
    };
    let row_held = row_locked(&f.db.pool, document).await;
    tx.rollback().await?;
    // The same set taken directly: the acquisition answers that the copy lock was refused, and while
    // its transaction is still open, the document row after it is not locked.
    let mut tx = f.db.pool.begin().await?;
    let pid = backend(&mut tx).await?;
    let held = match unless_it_waits(&f.db.pool, pid, set.acquire_unplanned(&mut tx)).await? {
        Some(held) => held,
        None => {
            // the backup lets go first, so the abandoned wait ends and the rollback can run
            end_copy(&mut backup).await?;
            tx.rollback().await.ok();
            anyhow::bail!("the acquisition waited for the backup instead of refusing");
        }
    };
    let direct_row_held = row_locked(&f.db.pool, document).await;
    tx.rollback().await?;
    end_copy(&mut backup).await?;
    let error = match planned {
        Ok(locked) => anyhow::bail!("the plan was accepted after its copy lock was refused: {locked:?}"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("backup"), "{error:?}");
    assert!(!row_held?, "the refused plan left its document row locked");
    let held = held?;
    assert!(!held.copy_free(), "the copy lock was taken while a backup copied");
    assert!(
        !direct_row_held?,
        "the acquisition locked the document after its refused copy lock"
    );
    Ok(())
}

/// A lock that fails in the database (here a lock timeout) answers its own error. The debug record of
/// the order is written only while the transaction can run it, so it never hides that error behind
/// PostgreSQL's "current transaction is aborted".
#[tokio::test]
async fn review_lock_order_a_failed_lock_answers_its_own_error() -> Result<()> {
    use ownhealth_core::lock_set::{LockSet, RowMode, lock_profile};
    let f = Fixture::new().await?;
    let mut holder = f.db.pool.begin().await?;
    lock_profile(&mut holder, f.profile(), RowMode::Update).await?;
    let mut tx = f.db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '200ms'")
        .execute(&mut *tx)
        .await?;
    let failed = lock_profile(&mut tx, f.profile(), RowMode::Share).await;
    tx.rollback().await?;
    holder.rollback().await?;
    let error = failed.expect_err("the profile row is held for update");
    assert!(lock_timed_out(&error), "the lock answered another error: {error:?}");
    // The same in one set that takes a lock first and fails on a later one: the order record then has
    // a lock to write, and still writes nothing into the aborted transaction.
    let document = f.document().await?;
    let mut holder = f.db.pool.begin().await?;
    LockSet::new()
        .document(document, RowMode::Update)
        .acquire_unplanned(&mut holder)
        .await?;
    let mut tx = f.db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '200ms'")
        .execute(&mut *tx)
        .await?;
    let failed = LockSet::new()
        .profile(f.profile(), RowMode::KeyShare)
        .document(document, RowMode::Share)
        .acquire_unplanned(&mut tx)
        .await;
    tx.rollback().await?;
    holder.rollback().await?;
    let error = failed.expect_err("the document row is held for update");
    assert!(lock_timed_out(&error), "the set answered another error: {error:?}");
    Ok(())
}

/// A file claim ranks after every export key: a debug build refuses an export key asked after one,
/// before the statement that would wait for it.
#[tokio::test]
async fn review_lock_order_an_export_key_after_a_file_claim_is_refused() -> Result<()> {
    use ownhealth_core::blobs::{BlobOwner, ClaimMode, claim};
    let f = Fixture::new().await?;
    let sha = "cd".repeat(32);
    let mut tx = f.db.pool.begin().await?;
    let _claim = claim(&mut tx, BlobOwner::Profile(f.profile()), &sha, ClaimMode::Write).await?;
    let asked = ownhealth_core::documents::lock_exports(&mut tx, f.profile(), "garmin").await;
    if cfg!(debug_assertions) {
        let error = asked.expect_err("an export key after a file claim");
        assert!(error.to_string().contains("lock order"), "{error}");
    } else {
        asked?;
    }
    tx.rollback().await?;
    // The other way round is the order.
    let mut tx = f.db.pool.begin().await?;
    ownhealth_core::documents::lock_exports(&mut tx, f.profile(), "garmin").await?;
    let _claim = claim(&mut tx, BlobOwner::Profile(f.profile()), &sha, ClaimMode::Write).await?;
    tx.rollback().await?;
    Ok(())
}

/// The SQLSTATE of a database error, if the error is one.
fn sqlstate(error: &ownhealth_core::Error) -> Option<String> {
    match error {
        ownhealth_core::Error::Db(sqlx::Error::Database(d)) => d.code().map(|c| c.to_string()),
        _ => None,
    }
}

/// After a file claim a profile or grant lock never waits: another profile, or a stronger mode of the
/// claim's own profile, held by another transaction fails at once with `lock_not_available` (55P03)
/// instead of waiting. A wait there would close a cycle with an upload that holds the profile rows in
/// share mode and waits for the claim exclusively. The mode held already passes, and a profile no other
/// transaction holds is taken at once.
#[tokio::test]
async fn review_lock_order_a_profile_lock_after_a_file_claim_never_waits() -> Result<()> {
    use ownhealth_core::blobs::{BlobOwner, ClaimMode, claim_writes};
    use ownhealth_core::lock_set::{RowMode, lock_profile};
    use sqlx::Connection;
    let f = Fixture::new().await?;
    let sha = "ab".repeat(32);
    let carmen = f.family.profile("carmen");
    // another transaction holds both profiles: Alex's in share mode, Carmen's exclusively
    let mut holder = f.db.pool.begin().await?;
    lock_profile(&mut holder, f.profile(), RowMode::Share).await?;
    lock_profile(&mut holder, carmen, RowMode::Update).await?;
    let mut tx = f.db.pool.begin().await?;
    let claim = claim_writes(
        &mut tx,
        &[(BlobOwner::Profile(f.profile()), sha.as_str())],
        ClaimMode::Write,
    )
    .await?;
    assert!(claim.covers(BlobOwner::Profile(f.profile()), &sha));
    lock_profile(&mut tx, f.profile(), RowMode::Share)
        .await
        .context("the profile in the mode the claim holds it")?;
    let pid = backend(&mut tx).await?;
    for (profile, mode) in [
        (f.profile(), RowMode::NoKeyUpdate),
        (f.profile(), RowMode::Update),
        (carmen, RowMode::Share),
    ] {
        let mut attempt = (*tx).begin().await?;
        let busy = unless_it_waits(&f.db.pool, pid, lock_profile(&mut attempt, profile, mode))
            .await?
            .context("a profile lock after a file claim waited")?;
        attempt.rollback().await?;
        let error = busy.expect_err("the holder keeps the profile");
        assert_eq!(
            sqlstate(&error).as_deref(),
            Some("55P03"),
            "{profile} {mode:?}: {error:?}"
        );
    }
    // a profile nobody else holds: taken at once
    let lucia = f.family.profile("lucia");
    assert!(lock_profile(&mut tx, lucia, RowMode::NoKeyUpdate).await?);
    tx.rollback().await?;
    holder.rollback().await?;
    Ok(())
}

/// The two-session cycle: a writer claims a file (its profile in share mode, the file shared) and then
/// needs its profile in a stronger mode, while an upload of the same file holds the profile in share
/// mode and waits for the file exclusively (`ClaimMode::WriteAlone`). If the upgrade waited, each
/// would wait for the other and PostgreSQL would abort one with a deadlock (40P01). The upgrade fails
/// at once with 55P03 instead; the writer rolls back, the upload finishes, and the writer's retry
/// finishes too. Neither session ever sees 40P01.
#[tokio::test]
async fn review_lock_order_an_upgrade_after_a_claim_and_a_write_alone_upload_both_finish() -> Result<()> {
    use ownhealth_core::blobs::{BlobOwner, ClaimMode, claim_writes};
    use ownhealth_core::lock_set::{RowMode, lock_profile};
    let f = Fixture::new().await?;
    let sha = "cd".repeat(32);
    let owner = BlobOwner::Profile(f.profile());
    let waiting_uploads = |pool: PgPool| async move {
        let n: i64 = sqlx::query_scalar(
            "select count(*) from pg_locks l join pg_stat_activity a on a.pid = l.pid \
             where not l.granted and l.locktype = 'advisory' and a.datname = current_database()",
        )
        .fetch_one(&pool)
        .await?;
        Ok::<_, sqlx::Error>(n)
    };
    let mut busy = 0;
    let mut upload = None;
    let mut done = false;
    for attempt in 0..5 {
        let mut writer = f.db.pool.begin().await?;
        let claimed = claim_writes(&mut writer, &[(owner, sha.as_str())], ClaimMode::Write).await;
        if let Err(error) = &claimed {
            assert_ne!(
                sqlstate(error).as_deref(),
                Some("40P01"),
                "the writer's claim deadlocked: {error:?}"
            );
        }
        let _claim = claimed?;
        if attempt == 0 {
            // the upload: its profile in share mode, then the file exclusively, which waits for the writer
            let (pool, sha) = (f.db.pool.clone(), sha.clone());
            upload = Some(tokio::spawn(async move {
                let mut tx = pool.begin().await?;
                let _claim = claim_writes(&mut tx, &[(owner, sha.as_str())], ClaimMode::WriteAlone).await?;
                tx.commit().await?;
                Ok::<_, ownhealth_core::Error>(())
            }));
            tokio::time::timeout(Duration::from_secs(15), async {
                while waiting_uploads(f.db.pool.clone()).await? == 0 {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Ok::<_, sqlx::Error>(())
            })
            .await
            .context("the upload never waited for the writer's claim")??;
        }
        let upgraded = tokio::time::timeout(
            Duration::from_secs(15),
            lock_profile(&mut writer, f.profile(), RowMode::NoKeyUpdate),
        )
        .await
        .context("the writer's upgrade hung")?;
        match upgraded {
            Ok(_) => {
                writer.commit().await?;
                done = true;
                break;
            }
            Err(error) => {
                assert_ne!(
                    sqlstate(&error).as_deref(),
                    Some("40P01"),
                    "the upgrade deadlocked: {error:?}"
                );
                assert_eq!(sqlstate(&error).as_deref(), Some("55P03"), "{error:?}");
                busy += 1;
                writer.rollback().await?;
                // the writer's claim is gone: the upload takes the file and commits
                if let Some(upload) = upload.take() {
                    let finished = tokio::time::timeout(Duration::from_secs(15), upload)
                        .await
                        .context("the upload hung")??;
                    if let Err(error) = &finished {
                        assert_ne!(
                            sqlstate(error).as_deref(),
                            Some("40P01"),
                            "the upload deadlocked: {error:?}"
                        );
                    }
                    finished?;
                }
            }
        }
    }
    assert!(done, "the writer never finished");
    assert_eq!(
        busy, 1,
        "the first upgrade met the upload's profile lock, the retry none"
    );
    assert!(upload.is_none(), "the upload finished");
    Ok(())
}

/// A plain-only claim (BlobOwner::Reference) sets the post-claim NOWAIT marker so a subsequent
/// conflicting profile lock fails immediately with 55P03 instead of waiting, while a failed
/// try_claim_writes leaves the marker unset.
#[tokio::test]
async fn plain_only_claim_enables_nowait_and_failed_try_leaves_it_unset() -> Result<()> {
    use ownhealth_core::blobs::{BlobOwner, ClaimMode, claim, try_claim_writes};
    use ownhealth_core::lock_set::{RowMode, lock_profile};
    let f = Fixture::new().await?;
    let sha = "cd".repeat(32);
    // Hold the profile row exclusively in a separate transaction.
    let mut holder = f.db.pool.begin().await?;
    assert!(lock_profile(&mut holder, f.profile(), RowMode::Update).await?);

    // 1. Plain-only shared claim must set ownhealth.claims_file so lock_profile uses NOWAIT.
    // Disable lock_timeout and bound statement_timeout so a regression that waits fails with
    // statement cancellation (57014) rather than a lock_timeout 55P03.
    let mut tx1 = f.db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '0'").execute(&mut *tx1).await?;
    sqlx::query("set local statement_timeout = '1s'")
        .execute(&mut *tx1)
        .await?;
    let _c = claim(&mut tx1, BlobOwner::Reference, &sha, ClaimMode::Write).await?;
    let err = lock_profile(&mut tx1, f.profile(), RowMode::Share)
        .await
        .expect_err("conflicting profile lock after plain-only claim must fail NOWAIT");
    assert_eq!(
        sqlstate(&err).as_deref(),
        Some("55P03"),
        "expected NOWAIT lock_not_available, got {err:?}"
    );
    // Distinguish NOWAIT (immediate) from lock_timeout: verify the setting itself is 'on'.
    let mut tx1_check = f.db.pool.begin().await?;
    let _c2 = claim(&mut tx1_check, BlobOwner::Reference, &sha, ClaimMode::Write).await?;
    let setting: Option<String> =
        sqlx::query_scalar("select pg_catalog.current_setting('ownhealth.claims_file', true)")
            .fetch_one(&mut *tx1_check)
            .await?;
    assert_eq!(
        setting.as_deref(),
        Some("on"),
        "plain-only claim must set ownhealth.claims_file"
    );
    tx1_check.rollback().await?;
    tx1.rollback().await?;

    // 2. Failed try_claim_writes after a partial acquisition must roll back both the marker and
    // the earlier blob lock. Remover holds profile A's blob lock and the shared plain-copy lock;
    // tx2 tries to claim the same hash for profile B, so it acquires B's blob lock and sets the
    // marker before failing on the shared plain-copy key.
    let profile_a = f.family.profile("alex");
    let profile_b = f.family.profile("sam");
    assert_ne!(profile_a, profile_b);
    let mut remover = f.db.pool.begin().await?;
    let _rem = claim(&mut remover, BlobOwner::Profile(profile_a), &sha, ClaimMode::Remove).await?;
    let (mut tx2, tx2_pid) = transaction(&f.db.pool).await?;
    let tried = try_claim_writes(&mut tx2, BlobOwner::Profile(profile_b), std::slice::from_ref(&sha)).await?;
    assert!(
        tried.is_none(),
        "try_claim_writes should fail while removal holds the shared plain-copy lock"
    );
    let setting: Option<String> =
        sqlx::query_scalar("select pg_catalog.current_setting('ownhealth.claims_file', true)")
            .fetch_one(&mut *tx2)
            .await?;
    assert_ne!(
        setting.as_deref(),
        Some("on"),
        "failed try_claim_writes must roll back ownhealth.claims_file"
    );
    let held_advisory: i64 =
        sqlx::query_scalar("select count(*) from pg_locks where pid = $1 and locktype = 'advisory'")
            .bind(tx2_pid)
            .fetch_one(&f.db.pool)
            .await?;
    assert_eq!(
        held_advisory, 0,
        "failed try_claim_writes must release profile B's earlier blob lock"
    );
    // Release remover while tx2 stays open, then verify another transaction can claim profile B
    // exclusively without waiting on a leaked lock from tx2.
    remover.rollback().await?;
    let mut probe = f.db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '0'").execute(&mut *probe).await?;
    sqlx::query("set local statement_timeout = '1s'")
        .execute(&mut *probe)
        .await?;
    let _probe_claim = claim(&mut probe, BlobOwner::Profile(profile_b), &sha, ClaimMode::Remove).await?;
    probe.rollback().await?;
    tx2.rollback().await?;
    holder.rollback().await?;
    Ok(())
}

/// lock_document_writing locks only the root document, its owner, and its write claims — never
/// child documents or export peers.
#[tokio::test]
async fn lock_document_writing_does_not_lock_child_documents() -> Result<()> {
    use ownhealth_core::lock_set::{RowMode, lock_document};
    use ownhealth_core::review_locks::lock_document_writing;
    let f = Fixture::new().await?;
    let parent = f.document().await?;
    let child = {
        let mut conn = f.db.pool.acquire().await?;
        let sha = "bc".repeat(32);
        let document = NewDocument::upload(f.family.household_id, Some(f.profile()), &sha, "application/pdf", 0);
        documents::create_document(&mut conn, &document).await?.id
    };
    assert_ne!(parent, child);
    sqlx::query("update document set flags = jsonb_build_object('parent_document', $1::text) where id = $2")
        .bind(parent.to_string())
        .bind(child)
        .execute(&f.db.pool)
        .await?;
    // Hold an exclusive lock on the child document.
    let mut child_tx = f.db.pool.begin().await?;
    let _ = lock_document(&mut child_tx, child, RowMode::Update).await?;

    // lock_document_writing on the parent must not wait for or lock the child.
    let mut parent_tx = f.db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '1s'")
        .execute(&mut *parent_tx)
        .await?;
    let sha = "ef".repeat(32);
    let _locked = lock_document_writing(&mut parent_tx, parent, &[sha]).await?;
    parent_tx.rollback().await?;
    child_tx.rollback().await?;
    Ok(())
}
