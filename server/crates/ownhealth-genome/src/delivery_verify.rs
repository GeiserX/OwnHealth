//! Integrity checks of genome assets (job `genome.verify_asset`). A file is read where it lives, in
//! 1 MiB chunks on a blocking thread: a reference straight from its root, a managed file through the
//! blob store. Nothing is copied to the app's disk and no file is held in memory. A wrong size answers
//! at once, before any hashing.

use std::io::Read;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::jobs::{self, Job, JobContext, JobError};
use ownhealth_core::{Error, Result};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::blocking;
use crate::delivery::{DATASET_FILES, VERIFY_JOB, check_relative_path, root_path};

/// `root/relative` with every symlink resolved, only when it is a file still under the root.
pub fn resolve_under(root: &Path, relative: &str) -> Option<PathBuf> {
    check_relative_path(relative).ok()?;
    let root = root.canonicalize().ok()?;
    let full = root.join(relative).canonicalize().ok()?;
    (full.starts_with(&root) && full.is_file()).then_some(full)
}

/// The size of a file under a root, or None when it is not there.
pub async fn file_size(root: &Path, relative: &str) -> Option<u64> {
    let (root, relative) = (root.to_path_buf(), relative.to_string());
    tokio::task::spawn_blocking(move || {
        resolve_under(&root, &relative)
            .and_then(|p| p.metadata().ok())
            .map(|m| m.len())
    })
    .await
    .ok()
    .flatten()
}

fn hash_reader(mut r: impl Read) -> std::io::Result<(String, u64)> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n_total = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        n_total += n as u64;
    }
    Ok((hex::encode(h.finalize()), n_total))
}

/// What one check found: one of `delivery::VERIFICATION` minus `unchecked`.
fn verdict(expected_size: i64, expected_sha: &str, got: Option<(String, u64)>) -> &'static str {
    match got {
        None => "missing",
        Some((_, size)) if size as i64 != expected_size => "size_mismatch",
        Some((sha, _)) if sha != expected_sha => "checksum_mismatch",
        Some(_) => "verified",
    }
}

#[derive(sqlx::FromRow)]
struct Target {
    profile_id: Uuid,
    storage: String,
    byte_size: Option<i64>,
    sha256: Option<String>,
    location_ref: Option<String>,
    document_sha: Option<Vec<u8>>,
    dataset_id: Option<Uuid>,
    dataset_file: Option<String>,
}

/// Where a managed asset's bytes are now (the sha256 the blob store files them under), if anywhere.
async fn managed_sha(conn: &mut PgConnection, t: &Target) -> Result<Option<String>> {
    if let Some(sha) = &t.document_sha {
        return Ok(Some(hex::encode(sha)));
    }
    let (Some(id), Some(file)) = (t.dataset_id, t.dataset_file.as_deref()) else {
        return Ok(None);
    };
    let Some((_, column)) = DATASET_FILES.iter().find(|(f, _)| *f == file) else {
        return Ok(None);
    };
    let sha: Option<Option<Vec<u8>>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select {column} from genome_dataset where id = $1 and profile_id = $2 and status <> 'retracted'"
    )))
    .bind(id)
    .bind(t.profile_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(sha.flatten().map(hex::encode))
}

/// Check one current asset now and store the result; returns it. An unavailable asset stays
/// `unchecked`. The database connection is not held while a file is read.
pub async fn verify_asset(
    pool: &sqlx::PgPool,
    blobs: &BlobStore,
    roots: &[(String, PathBuf)],
    asset_id: Uuid,
) -> Result<&'static str> {
    let mut conn = pool.acquire().await?;
    // a managed document counts only while it is still an active document of the same profile
    let target: Option<Target> = sqlx::query_as(
        "select a.profile_id, a.storage, a.byte_size, a.sha256, a.location_ref, d.blob_sha256 as document_sha, \
         a.dataset_id, a.dataset_file from genome_asset a \
         left join document d on d.id = a.document_id and d.profile_id = a.profile_id and d.status = 'active' \
         where a.id = $1 and a.status = 'current'",
    )
    .bind(asset_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(t) = target else {
        return Err(Error::NotFound("No such genome file.".into()));
    };
    let (Some(size), Some(sha)) = (t.byte_size, t.sha256.clone()) else {
        return Ok("unchecked");
    };
    let state = match t.storage.as_str() {
        "reference" => {
            let (root, relative) = t
                .location_ref
                .as_deref()
                .and_then(|l| l.split_once(':'))
                .unwrap_or_default();
            match root_path(roots, root) {
                None => "unreachable",
                Some(root) => {
                    let (root, relative) = (root.to_path_buf(), relative.to_string());
                    drop(conn);
                    let got = blocking(move || {
                        let Some(path) = resolve_under(&root, &relative) else {
                            return Ok(None);
                        };
                        let len = path.metadata()?.len();
                        if len as i64 != size {
                            return Ok(Some((String::new(), len)));
                        }
                        Ok(Some(hash_reader(std::fs::File::open(path)?)?))
                    })
                    .await?;
                    conn = pool.acquire().await?;
                    verdict(size, &sha, got)
                }
            }
        }
        "managed" => match managed_sha(&mut conn, &t).await? {
            None => "missing",
            Some(stored) => {
                let owner = BlobOwner::Profile(t.profile_id);
                let blobs = blobs.clone();
                drop(conn);
                let got = blocking(move || {
                    if !blobs.exists(owner, &stored) {
                        return Ok(None);
                    }
                    let len = blobs.size(owner, &stored)?;
                    if len as i64 != size {
                        return Ok(Some((String::new(), len)));
                    }
                    Ok(Some(hash_reader(blobs.open_seek(owner, &stored)?)?))
                })
                .await?;
                conn = pool.acquire().await?;
                verdict(size, &sha, got)
            }
        },
        _ => "unchecked",
    };
    if state != "unchecked" {
        sqlx::query(
            "update genome_asset set verification_state = $2, verified_at = now() where id = $1 and status = 'current'",
        )
        .bind(asset_id)
        .bind(state)
        .execute(&mut *conn)
        .await?;
    }
    Ok(state)
}

async fn verify_job(ctx: JobContext, job: Job) -> jobs::HandlerResult {
    let asset = job.uuid("asset_id")?;
    match verify_asset(&ctx.pool, &ctx.blobs, &ctx.settings.genome_roots, asset).await {
        Ok(state) => Ok(Some(json!({"asset_id": asset, "verification_state": state}))),
        // retracted or deleted since it was queued: nothing to check
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(JobError::from(e)),
    }
}

fn verify_job_handler(ctx: JobContext, job: Job) -> BoxFuture<'static, jobs::HandlerResult> {
    Box::pin(verify_job(ctx, job))
}

pub fn register() {
    jobs::register_handler(VERIFY_JOB, verify_job_handler);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts() {
        let sha = "ab".repeat(32);
        assert_eq!(verdict(3, &sha, None), "missing");
        assert_eq!(verdict(3, &sha, Some((sha.clone(), 4))), "size_mismatch");
        assert_eq!(verdict(3, &sha, Some(("cd".repeat(32), 3))), "checksum_mismatch");
        assert_eq!(verdict(3, &sha, Some((sha.clone(), 3))), "verified");
    }

    #[test]
    fn a_symlink_out_of_the_root_is_not_under_it() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        std::fs::write(outside.path().join("secret.txt"), b"x")?;
        std::fs::write(root.path().join("in.bam"), b"abc")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.path().join("link.bam"))?;
        assert!(resolve_under(root.path(), "in.bam").is_some());
        assert!(resolve_under(root.path(), "link.bam").is_none());
        assert!(resolve_under(root.path(), "../secret.txt").is_none());
        assert!(resolve_under(root.path(), "missing.bam").is_none());
        let (sha, n) = hash_reader(&b"abc"[..])?;
        assert_eq!(
            (sha.as_str(), n),
            ("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", 3)
        );
        Ok(())
    }
}
