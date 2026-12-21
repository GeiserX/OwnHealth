//! An arrival of an account export takes its export key before it claims its bytes. With the claim
//! first, three transactions closed a cycle: the arrival held the file's claim and waited for the
//! export key; a move held that key and asked for the same file's claim; a removal of the file, queued
//! behind the arrival's claim, stood in front of the move. PostgreSQL breaks such a cycle only after
//! `deadlock_timeout`, by moving the move ahead of the removal, so each one stalled every path in it.
//! Synthetic bytes only.

mod common;

use std::io::{Cursor, Write};
use std::time::Duration;

use anyhow::{Context, Result};
use common::family;
use ownhealth_core::arrive::{Arrival, arrive, store_arrival};
use ownhealth_core::blobs::{BlobOwner, BlobStore, ClaimMode, Removed, claim, remove_unheld_upload, sha256_of};
use ownhealth_core::documents::lock_exports;
use ownhealth_core::testing::TestDb;
use sqlx::{PgPool, Postgres, Transaction};
use zip::write::SimpleFileOptions;

/// A Garmin account export with one daily summary: what `arrive` imports with the `garmin` export key.
fn garmin_export() -> Result<Vec<u8>> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer.start_file(
        "DI_CONNECT/DI-Connect-Aggregator/UDSFile_rivera.json",
        SimpleFileOptions::default(),
    )?;
    writer.write_all(b"[]")?;
    Ok(writer.finish()?.into_inner())
}

/// A transaction whose waits PostgreSQL leaves alone for a minute, so a cycle shows as a stall, and
/// its backend.
async fn transaction(pool: &PgPool) -> Result<(Transaction<'static, Postgres>, i32)> {
    let mut tx = pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '60s'")
        .execute(&mut *tx)
        .await?;
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    Ok((tx, pid))
}

/// Wait until backend `pid` waits for a lock that backend `blocker` holds.
async fn wait_behind(pool: &PgPool, pid: i32, blocker: i32) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let waiting: bool = sqlx::query_scalar("select $2 = any(pg_catalog.pg_blocking_pids($1))")
                .bind(pid)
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
    .with_context(|| format!("backend {pid} never waited behind {blocker}"))??;
    Ok(())
}

/// The answer of `call`, run on backend `pid`, when the backend never waits for a lock before it. A
/// lock wait seen first is an error, and so is no answer in 60 s: an ordering check with a hang guard,
/// never a wall-clock budget for "at once".
async fn answers_without_waiting<T>(pool: &PgPool, pid: i32, call: impl std::future::Future<Output = T>) -> Result<T> {
    let waits = async {
        loop {
            let waiting: bool = sqlx::query_scalar("select cardinality(pg_catalog.pg_blocking_pids($1)) > 0")
                .bind(pid)
                .fetch_one(pool)
                .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::select! {
            biased;
            answer = call => Ok(answer),
            seen = waits => {
                seen?;
                anyhow::bail!("backend {pid} waited for a lock before it answered")
            }
        }
    })
    .await
    .with_context(|| format!("backend {pid} gave no answer and no lock wait in 60 s"))?
}

/// The advisory locks backend `pid` holds.
async fn advisory_locks(pool: &PgPool, pid: i32) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from pg_catalog.pg_locks where pid = $1 and locktype = 'advisory' and granted",
    )
    .bind(pid)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
async fn an_export_arrival_holds_no_file_claim_while_it_waits_for_its_export_key() -> Result<()> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut conn = db.pool.acquire().await?;
    let fam = family(&mut conn).await?;
    drop(conn);
    let (household, alex) = (fam.household_id, fam.profile("alex"));
    let data = garmin_export()?;
    let (sha, size) = (sha256_of(&data), data.len() as i64);

    // A move of a Garmin document onto Alex holds the export key.
    let (mut moving, moving_pid) = transaction(&db.pool).await?;
    lock_exports(&mut moving, alex, "garmin").await?;

    // The same export arrives for Alex, and waits for the key.
    let (mut arriving, arriving_pid) = transaction(&db.pool).await?;
    let arrival = {
        let (blobs, sha) = (blobs.clone(), sha.clone());
        tokio::spawn(async move {
            store_arrival(&mut arriving, &blobs, alex, Some("garmin-export.zip"), data).await?;
            let arrived = arrive(
                &mut arriving,
                &blobs,
                &Arrival::new(household, alex, "upload", &sha, size),
            )
            .await?;
            arriving.commit().await?;
            Ok::<_, ownhealth_core::Error>(arrived)
        })
    };
    wait_behind(&db.pool, arriving_pid, moving_pid).await?;
    assert_eq!(
        advisory_locks(&db.pool, arriving_pid).await?,
        0,
        "the arrival claimed its file before its export key"
    );

    // A removal of Alex's copy of the same bytes, queued now, waits for nothing.
    let (mut removing, removing_pid) = transaction(&db.pool).await?;
    let removal = {
        let blobs = blobs.clone();
        let sha = sha.clone();
        tokio::spawn(async move {
            let removed = remove_unheld_upload(&mut removing, &blobs, alex, &sha).await?;
            removing.commit().await?;
            Ok::<_, ownhealth_core::Error>(removed)
        })
    };
    let removed = answers_without_waiting(&db.pool, removing_pid, removal)
        .await
        .with_context(|| format!("the removal (backend {removing_pid}) waited behind the arrival's claim"))???;
    assert!(matches!(removed, Removed::Done(_)), "{removed:?}");

    // The move claims the file it brings, and never waits for the removal or the arrival.
    answers_without_waiting(
        &db.pool,
        moving_pid,
        claim(&mut moving, BlobOwner::Profile(alex), &sha, ClaimMode::Write),
    )
    .await
    .context("the move's claim of the file waited: a cycle of three")??;
    moving.commit().await?;

    // Then the arrival goes on, under its key and its claim.
    let arrived = tokio::time::timeout(Duration::from_secs(15), arrival)
        .await
        .context("the arrival never finished")???;
    assert!(
        matches!(
            arrived,
            ownhealth_core::arrive::Arrived::Queued { kind: "garmin_zip", .. }
        ),
        "{arrived:?}"
    );
    assert!(blobs.exists(BlobOwner::Profile(alex), &sha));
    Ok(())
}
