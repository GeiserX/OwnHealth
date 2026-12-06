//! Exercise the production entry points against a real profile delete or genome retraction.
//! Each race advances only after PostgreSQL reports the expected blocking backend.

use std::time::Duration;

use anyhow::{Context, Result};
use ownhealth_core::access::Principal;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::documents::{self, NewDocument};
use ownhealth_core::jobs::JobContext;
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
        let db = TestDb::new().await?;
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

async fn delete_after_wait(f: &Fixture, mut tx: Transaction<'_, Postgres>, pid: i32) -> Result<()> {
    wait_for_lock(&f.db.pool, pid).await?;
    ownhealth_auth::household::delete_profile(&mut tx, f.profile())
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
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

#[tokio::test]
async fn review_lock_order_study_restore_and_profile_delete() -> Result<()> {
    let f = Fixture::new().await?;
    let document = f.document().await?;
    let mut conn = f.db.pool.acquire().await?;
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
    let (mut tx, pid) = f.deleting().await?;
    sqlx::query("select id from imaging_study where id = $1 for update")
        .bind(study)
        .execute(&mut *tx)
        .await?;
    let restore = async {
        let mut tx = f.db.pool.begin().await?;
        let profiles = documents::retracted_study_profiles(&mut tx, document).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(profiles)
    };
    let (restored, deleted) = tokio::join!(restore, delete_after_wait(&f, tx, pid));
    deleted.with_context(|| format!("study restore returned {restored:?}"))?;
    assert!(restored?.is_empty());
    Ok(())
}
