//! Lane H: the `backup | restore | verify-restore | seal-legacy` commands of the binary, and the restic recipe in
//! deploy/restic/ run end to end against a local restic repository (`tests/ops/test_backup_restore.py`
//! CLI case, `tests/ops/test_restic_scripts.py`).
//!
//! Needs pg_dump/pg_restore 17 on PATH or in OWNHEALTH_PG_BINDIR (see ownhealth-ops/tests/backup.rs).
//! The restic cases need restic on PATH: skipped without it, except in CI.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::config::Settings;
use ownhealth_core::demo::seed_demo;
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::testing::TestDb;
use serde_json::Value;
use sqlx::Connection;

type R = anyhow::Result<()>;

const BIN: &str = env!("CARGO_BIN_EXE_ownhealth");

fn deploy() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../deploy/restic")
}

async fn seeded(dir: &Path) -> anyhow::Result<(TestDb, Settings)> {
    ownhealth_ops::register();
    let db = TestDb::new().await?;
    let settings = db.settings(&dir.join("live"))?;
    let blobs = BlobStore::for_settings(&settings)?;
    assert!(seed_demo(&db.pool, &settings, &blobs, false).await?);
    Ok((db, settings))
}

/// The binary on this fixture's database and data folder. The anchor and keyring folders are the
/// fixture's too, whatever the environment that runs the tests sets.
fn ownhealth(s: &Settings, args: &[&str]) -> anyhow::Result<Output> {
    Ok(Command::new(BIN)
        .args(args)
        .env("OWNHEALTH_DATABASE_URL", &s.database_url)
        .env("OWNHEALTH_DATA_DIR", &s.data_dir)
        .env("OWNHEALTH_ANCHOR_DIR", s.anchor_path())
        .env("OWNHEALTH_KEYRING_DIR", s.keyring_path())
        .env("OWNHEALTH_SECRETS_KEY", s.secrets_key.as_deref().unwrap_or_default())
        .env_remove("OWNHEALTH_ANCHOR_DIR_FILE")
        .env_remove("OWNHEALTH_KEYRING_DIR_FILE")
        .env_remove("OWNHEALTH_SECRETS_KEY_FILE")
        .output()?)
}

/// An install that never set OWNHEALTH_KEYRING_DIR (an older compose file) keeps the keyring on the
/// data volume, where a host-level volume backup versions it. The backup still runs, and says so on
/// stderr, which backup.log keeps.
#[tokio::test]
async fn a_backup_with_the_keyring_on_the_data_volume_says_so() -> R {
    let dir = tempfile::tempdir()?;
    let (_db, s) = seeded(dir.path()).await?;
    let archive = dir.path().join("backup");
    let out = Command::new(BIN)
        .args(["backup", &archive.display().to_string()])
        .env("OWNHEALTH_DATABASE_URL", &s.database_url)
        .env("OWNHEALTH_DATA_DIR", &s.data_dir)
        .env("OWNHEALTH_ANCHOR_DIR", s.anchor_path())
        .env("OWNHEALTH_SECRETS_KEY", s.secrets_key.as_deref().unwrap_or_default())
        .env_remove("OWNHEALTH_KEYRING_DIR")
        .env_remove("OWNHEALTH_ANCHOR_DIR_FILE")
        .env_remove("OWNHEALTH_KEYRING_DIR_FILE")
        .env_remove("OWNHEALTH_SECRETS_KEY_FILE")
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(s.data_dir.join("keyring").join("keyring.json").is_file());
    assert!(
        stderr.contains("OWNHEALTH_KEYRING_DIR is not set") && stderr.contains("data volume"),
        "{stderr}"
    );
    // the control: the same backup with the variable set says nothing of it
    let again = ownhealth(&s, &["backup", &dir.path().join("backup2").display().to_string()])?;
    assert!(again.status.success());
    assert!(!String::from_utf8_lossy(&again.stderr).contains("OWNHEALTH_KEYRING_DIR is not set"));
    Ok(())
}

/// The keyring copy at hand is older than the backup: `restore` refuses it and names the flag, and
/// `restore --allow-missing-keys` loads every record, opens the files of the profiles whose key the
/// copy holds, and lists the others under `keys.missing`.
#[tokio::test]
async fn cli_restore_can_go_on_without_the_keys_a_stale_keyring_lacks() -> R {
    let dir = tempfile::tempdir()?;
    let (_db, s) = seeded(dir.path()).await?;
    let archive = dir.path().join("backup");
    let out = ownhealth(&s, &["backup", &archive.display().to_string()])?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let file = ownhealth_core::keyfile::path(&s);
    let mut ring = ownhealth_core::keyfile::read(&file)?.unwrap_or_default();
    let lost = ring.profiles.keys().next().copied().unwrap_or_default();
    ring.profiles.remove(&lost);
    ownhealth_core::keyfile::write(&s.keyring_path(), &ring)?;
    let fresh_db = TestDb::empty().await?;
    let mut fresh = fresh_db.settings(&dir.path().join("fresh"))?;
    fresh.secrets_key = s.secrets_key.clone();
    fresh.keyring_dir = Some(s.keyring_path());
    let refused = ownhealth(&fresh, &["restore", &archive.display().to_string()])?;
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--allow-missing-keys"));
    let done = ownhealth(
        &fresh,
        &["restore", "--allow-missing-keys", &archive.display().to_string()],
    )?;
    assert_eq!(done.status.code(), Some(0), "{}", String::from_utf8_lossy(&done.stderr));
    let report: Value = serde_json::from_slice(&done.stdout)?;
    assert_eq!(report["keys"]["missing"], serde_json::json!([lost]), "{report:#}");
    Ok(())
}

/// Remove one file of a backup and change another: their keys.
fn lose_two_files(archive: &Path) -> anyhow::Result<[String; 2]> {
    let mut files = ownhealth_core::blobs::tree_files(&archive.join("blobs"))?.into_iter();
    let ((gone, gone_path), (changed, path)) = files.next().zip(files.next()).expect("two files in the backup");
    std::fs::remove_file(gone_path)?;
    let mut bytes = std::fs::read(&path)?;
    bytes.push(b'x');
    std::fs::remove_file(&path)?; // stored read-only
    std::fs::write(&path, bytes)?;
    Ok([gone, changed])
}

const INCOMPLETE: &str = "This restore is incomplete, because you chose --allow-missing-files. Missing files: 1. \
                          Damaged files: 1. None of them was put in place. The lines above name them, and so does \
                          blobs.left_out in the report.";

/// `restore` names every lost file and the flag, and loads nothing. `restore --allow-missing-files`
/// loads the rest, keeps stdout to the report, and ends by naming each lost file with its documents and
/// saying that the restore is incomplete.
#[tokio::test]
async fn cli_restore_can_go_on_without_the_files_a_backup_lost() -> R {
    let dir = tempfile::tempdir()?;
    let (_db, s) = seeded(dir.path()).await?;
    let archive = dir.path().join("backup");
    let out = ownhealth(&s, &["backup", &archive.display().to_string()])?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let lost = lose_two_files(&archive)?;
    let fresh_db = TestDb::empty().await?;
    let mut fresh = fresh_db.settings(&dir.path().join("fresh"))?;
    fresh.secrets_key = s.secrets_key.clone();
    fresh.keyring_dir = Some(s.keyring_path());
    let refused = ownhealth(&fresh, &["restore", &archive.display().to_string()])?;
    assert_eq!(refused.status.code(), Some(1));
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(lost.iter().all(|key| said.contains(key)), "{said}");
    assert!(said.contains("--allow-missing-files"), "{said}");
    let done = ownhealth(
        &fresh,
        &["restore", "--allow-missing-files", &archive.display().to_string()],
    )?;
    let said = String::from_utf8_lossy(&done.stderr);
    assert_eq!(done.status.code(), Some(0), "{said}");
    let report: Value = serde_json::from_slice(&done.stdout)?;
    let files = report["blobs"]["left_out"].as_array().cloned().unwrap_or_default();
    let listed: Vec<&str> = files.iter().filter_map(|f| f["blob"].as_str()).collect();
    assert_eq!(listed, lost, "{report:#}");
    let mut end = Vec::new();
    for (file, fault) in files.iter().zip(["missing", "damaged"]) {
        assert_eq!(file["fault"], fault, "{report:#}");
        let ids: Vec<&str> = file["documents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let documents = if ids.is_empty() {
            String::new()
        } else {
            format!(", document {}", ids.join(", "))
        };
        end.push(format!(
            "left out, {fault}: blob {}{documents}",
            file["blob"].as_str().unwrap_or_default()
        ));
    }
    end.push(INCOMPLETE.to_string());
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(lines[lines.len().saturating_sub(3)..], end, "{said}");
    Ok(())
}

#[tokio::test]
async fn cli_verify_restore_exits_non_zero_on_a_mismatch() -> R {
    let dir = tempfile::tempdir()?;
    let (_db, s) = seeded(dir.path()).await?;
    let archive = dir.path().join("backup");
    let out = ownhealth(&s, &["backup", &archive.display().to_string()])?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8(out.stdout)?.trim(), archive.display().to_string());
    let ok = ownhealth(&s, &["verify-restore", &archive.display().to_string()])?;
    assert_eq!(ok.status.code(), Some(0), "{}", String::from_utf8_lossy(&ok.stdout));
    let path = archive.join("manifest.json");
    let mut m: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    m["tables"]["profile"] = Value::from(m["tables"]["profile"].as_i64().unwrap_or(0) + 1);
    std::fs::write(&path, serde_json::to_vec(&m)?)?;
    let bad = ownhealth(&s, &["verify-restore", &archive.display().to_string()])?;
    assert_eq!(bad.status.code(), Some(1));
    assert!(String::from_utf8(bad.stdout)?.contains("\"ok\": false"));
    // an OpsError is one line on stderr and exit 1, as in Python
    let err = ownhealth(
        &s,
        &["verify-restore", &dir.path().join("nowhere").display().to_string()],
    )?;
    assert_eq!(err.status.code(), Some(1));
    assert!(String::from_utf8(err.stderr)?.contains("error: "));
    Ok(())
}

/// `seal-legacy` on an upgraded install: one of Alex's reports still in the plain layout. A dry run
/// reports it and changes nothing; a run seals it under his key and removes the plain copy; a second
/// run has nothing left to do. Each prints its JSON report and exits 0.
#[tokio::test]
async fn cli_seal_legacy_dry_run_then_run_then_nothing_left() -> R {
    let dir = tempfile::tempdir()?;
    let (db, s) = seeded(dir.path()).await?;
    let bytes = format!("%PDF-1.4 LabNorte report stored by 0.4.0 {}", uuid::Uuid::new_v4());
    let sha = BlobStore::new(s.blobs_path())?.put_bytes(BlobOwner::Reference, bytes.as_bytes())?;
    let (alex, household): (uuid::Uuid, uuid::Uuid) =
        sqlx::query_as("select id, household_id from profile where slug = 'alex'")
            .fetch_one(&db.pool)
            .await?;
    let mut c = db.pool.acquire().await?;
    let doc = NewDocument::upload(household, Some(alex), &sha, "application/pdf", bytes.len() as i64);
    create_document(&mut c, &doc).await?;
    drop(c);
    let plain = s
        .blobs_path()
        .join("sha256")
        .join(&sha[..2])
        .join(&sha[2..4])
        .join(&sha);
    assert!(plain.exists(), "{}", plain.display());
    let seal = |args: &[&str]| -> anyhow::Result<Value> {
        let out = ownhealth(&s, args)?;
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        Ok(serde_json::from_slice(&out.stdout)?)
    };
    let dry = seal(&["seal-legacy", "--dry-run"])?;
    assert_eq!(dry["ok"], true, "{dry:#}");
    assert_eq!(dry["dry_run"], true, "{dry:#}");
    assert!(dry["files"]["sealed"].as_u64() >= Some(1), "{dry:#}");
    assert!(plain.exists(), "a dry run removed the plain file");
    let run = seal(&["seal-legacy"])?;
    assert_eq!(run["ok"], true, "{run:#}");
    assert!(run["files"]["removed"].as_u64() >= Some(1), "{run:#}");
    assert!(!plain.exists(), "the plain copy stayed");
    let store = BlobStore::for_settings(&s)?;
    assert_eq!(store.get_bytes(BlobOwner::Profile(alex), &sha)?, bytes.as_bytes());
    let again = seal(&["seal-legacy"])?;
    assert_eq!(again["files"]["sealed"], 0, "{again:#}");
    assert_eq!(again["files"]["removed"], 0, "{again:#}");
    Ok(())
}

/// `seal-legacy` exits 1 when a file could not be sealed (one whose bytes no longer match its
/// sha256), with the JSON report on stdout naming it; the file stays as it was.
#[tokio::test]
async fn cli_seal_legacy_exits_1_when_a_file_cannot_be_sealed() -> R {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let (db, s) = seeded(dir.path()).await?;
    let bytes = format!("%PDF-1.4 LabNorte report stored by 0.4.0 {}", uuid::Uuid::new_v4());
    let sha = BlobStore::new(s.blobs_path())?.put_bytes(BlobOwner::Reference, bytes.as_bytes())?;
    let (alex, household): (uuid::Uuid, uuid::Uuid) =
        sqlx::query_as("select id, household_id from profile where slug = 'alex'")
            .fetch_one(&db.pool)
            .await?;
    let mut c = db.pool.acquire().await?;
    let doc = NewDocument::upload(household, Some(alex), &sha, "application/pdf", bytes.len() as i64);
    create_document(&mut c, &doc).await?;
    drop(c);
    let plain = s
        .blobs_path()
        .join("sha256")
        .join(&sha[..2])
        .join(&sha[2..4])
        .join(&sha);
    std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o640))?;
    std::fs::write(&plain, b"%PDF-1.4 not the bytes the sha256 names")?;
    let out = ownhealth(&s, &["seal-legacy"])?;
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(report["ok"], false, "{report:#}");
    assert_eq!(report["files"]["failed"], 1, "{report:#}");
    assert!(report["errors"].to_string().contains(&sha), "{report:#}");
    assert!(plain.exists(), "the file that could not be sealed went");
    Ok(())
}

/// The audit anchor seen from cron: once the database owner has edited an entry and hashed the log
/// again, `ownhealth backup` exits 1 with one line that says why, and writes no backup.
#[tokio::test]
async fn cli_backup_exits_non_zero_when_the_anchored_head_no_longer_matches() -> R {
    let dir = tempfile::tempdir()?;
    let (db, s) = seeded(dir.path()).await?;
    let mut c = db.pool.acquire().await?;
    let read = ownhealth_core::audit::AuditEvent::new("system", "job", "read");
    ownhealth_core::audit::write_audit(&mut c, &read).await?;
    drop(c);
    let first = dir.path().join("b1");
    let out = ownhealth(&s, &["backup", &first.display().to_string()])?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(s.anchor_path().join("audit-head.json").is_file());
    sqlx::raw_sql(
        "alter table audit_event disable trigger user; alter table audit_chain disable trigger user; \
         update audit_event set tool = 'rewritten' where id = (select min(id) from audit_event); \
         do $$ declare c record; prev bytea := decode(repeat('00', 32), 'hex'); h bytea; begin \
           for c in select seq, event_id from audit_chain order by seq loop \
             select sha256(prev || oh_audit_row_v1(e)) into h from audit_event e where e.id = c.event_id; \
             update audit_chain set prev_hash = prev, hash = h where seq = c.seq; \
             prev := h; \
           end loop; end $$; \
         alter table audit_event enable trigger user; alter table audit_chain enable trigger user",
    )
    .execute(&db.pool)
    .await?;
    let second = dir.path().join("b2");
    let out = ownhealth(&s, &["backup", &second.display().to_string()])?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("error: backup refused: the audit log no longer matches"),
        "{stderr}"
    );
    assert!(!second.join("manifest.json").exists());
    Ok(())
}

#[tokio::test]
async fn cli_reads_the_database_url_from_its_file() -> R {
    let dir = tempfile::tempdir()?;
    let db = TestDb::new().await?;
    let s = db.settings(&dir.path().join("live"))?;
    let file = dir.path().join("database_url");
    std::fs::write(&file, &s.database_url)?;
    // only the _FILE variable, as a compose secret sets it
    let out = Command::new(BIN)
        .arg("migrate")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("OWNHEALTH_DATABASE_URL_FILE", &file)
        .env("OWNHEALTH_DATA_DIR", &s.data_dir)
        .output()?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    Ok(())
}

/// Without OWNHEALTH_SECRETS_KEY the app, the worker and the backup refuse to start, with one line
/// that says how to make one; migrate (above) needs none.
#[tokio::test]
async fn cli_refuses_to_start_without_the_secrets_key() -> R {
    let dir = tempfile::tempdir()?;
    let db = TestDb::new().await?;
    let s = db.settings(&dir.path().join("live"))?;
    let backup = dir.path().join("backup").display().to_string();
    for args in [vec!["serve"], vec!["worker"], vec!["backup", backup.as_str()]] {
        let out = Command::new(BIN)
            .args(&args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("OWNHEALTH_DATABASE_URL", &s.database_url)
            .env("OWNHEALTH_DATA_DIR", &s.data_dir)
            .output()?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} started: {err}");
        assert_eq!(err.trim_end().lines().count(), 1, "{args:?}: {err}");
        assert!(
            err.contains("OWNHEALTH_SECRETS_KEY is not set") && err.contains("openssl rand -base64 32"),
            "{args:?}: {err}"
        );
    }
    assert!(!dir.path().join("backup").exists());
    // a restore needs the key the backup was made with: a new one never opens it
    for args in [
        vec!["restore", backup.as_str()],
        vec!["verify-restore", backup.as_str()],
    ] {
        let out = Command::new(BIN)
            .args(&args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("OWNHEALTH_DATABASE_URL", &s.database_url)
            .env("OWNHEALTH_DATA_DIR", &s.data_dir)
            .output()?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} started: {err}");
        assert_eq!(err.trim_end().lines().count(), 1, "{args:?}: {err}");
        assert!(
            err.contains("OWNHEALTH_SECRETS_KEY is not set")
                && err.contains("the key the backup was made with")
                && !err.contains("openssl rand"),
            "{args:?}: {err}"
        );
    }
    Ok(())
}

/// `cmd` run until it exits or `secs` pass (then killed): its exit status, if it ended, and stderr.
fn run_for(mut cmd: Command, secs: u64) -> anyhow::Result<(Option<std::process::ExitStatus>, String)> {
    let mut child = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if std::time::Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        std::io::Read::read_to_string(&mut e, &mut err)?;
    }
    Ok((status, err))
}

/// A start with a well-formed OWNHEALTH_SECRETS_KEY that is not the one the stored profile keys were
/// made with is refused before anything listens or writes a key: new profiles would otherwise get
/// keys the right key never opens. A fresh install, with no profile key yet, starts.
#[tokio::test]
async fn cli_refuses_to_start_with_another_secrets_key() -> R {
    let dir = tempfile::tempdir()?;
    let db = TestDb::new().await?;
    let right = db.settings(&dir.path().join("live"))?;
    // a fresh install starts and stores its first profile keys
    let out = ownhealth(&right, &["demo-seed"])?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let keys = || async {
        let rows: Vec<(Vec<u8>, i64)> =
            sqlx::query_as("select kek_fingerprint, count(*) from profile_key group by 1 order by 1")
                .fetch_all(&db.pool)
                .await?;
        anyhow::Ok(rows)
    };
    let before = keys().await?;
    assert_eq!(before.len(), 1, "{before:?}");
    let mut wrong = right.clone();
    wrong.secrets_key = Some(ownhealth_core::testing::random_secrets_key());
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port()
        .to_string();
    for args in [vec!["worker"], vec!["serve"], vec!["demo-seed", "--force"]] {
        let mut cmd = Command::new(BIN);
        cmd.args(&args)
            .env("OWNHEALTH_DATABASE_URL", &wrong.database_url)
            .env("OWNHEALTH_DATA_DIR", &wrong.data_dir)
            .env("OWNHEALTH_ANCHOR_DIR", wrong.anchor_path())
            .env(
                "OWNHEALTH_SECRETS_KEY",
                wrong.secrets_key.as_deref().unwrap_or_default(),
            )
            .env("OWNHEALTH_DEV_AUTH", "1")
            .env("OWNHEALTH_HOST", "127.0.0.1")
            .env("OWNHEALTH_PORT", &port)
            .env_remove("OWNHEALTH_ANCHOR_DIR_FILE")
            .env_remove("OWNHEALTH_SECRETS_KEY_FILE");
        let (status, err) = run_for(cmd, 30)?;
        assert!(status.is_some(), "{args:?} kept running with another key: {err}");
        assert!(!status.is_some_and(|s| s.success()), "{args:?} succeeded: {err}");
        let line = err.trim_end().lines().last().unwrap_or_default().to_string();
        assert!(
            line.starts_with("error: ")
                && line.contains("OWNHEALTH_SECRETS_KEY")
                && line.contains("deploy/README.md")
                && !line.contains(wrong.secrets_key.as_deref().unwrap_or("-"))
                && !line.contains(right.secrets_key.as_deref().unwrap_or("-")),
            "{args:?}: {err}"
        );
        assert!(!err.contains("listening"), "{args:?} listened: {err}");
    }
    assert_eq!(keys().await?, before, "a key was stored under another key");
    // the right key still starts
    let out = ownhealth(&right, &["demo-seed"])?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    Ok(())
}

/// `migrate` runs only as the owner of the database. Run by another role, a superuser here, the
/// tables and the SECURITY DEFINER chain function would belong to that role, and the database owner,
/// who owns schema public, could drop them and put its own in their place. The control hands the
/// database to the migrating role, and the same command then runs.
#[tokio::test]
async fn cli_migrate_refuses_a_database_it_does_not_own() -> R {
    let dir = tempfile::tempdir()?;
    let db = TestDb::empty().await?;
    let s = db.settings(&dir.path().join("live"))?;
    let owner = format!("oh_test_own_{}", ownhealth_core::ids::token_hex(4));
    let mut admin = sqlx::PgConnection::connect(&ownhealth_core::testing::admin_url()).await?;
    let result: R = async {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "create role \"{owner}\" nologin; alter database \"{}\" owner to \"{owner}\"",
            db.name
        )))
        .execute(&mut admin)
        .await?;
        let out = ownhealth(&s, &["migrate"])?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::ensure!(out.status.code() == Some(1), "migrate must refuse: {stderr}");
        anyhow::ensure!(stderr.contains(&format!("owner of database {}", db.name)), "{stderr}");
        let tables: i64 = sqlx::query_scalar("select count(*) from pg_tables where schemaname = 'public'")
            .fetch_one(&db.pool)
            .await?;
        anyhow::ensure!(tables == 0, "the refused run made {tables} tables");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "alter database \"{}\" owner to current_user",
            db.name
        )))
        .execute(&mut admin)
        .await?;
        let out = ownhealth(&s, &["migrate"])?;
        anyhow::ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Ok(())
    }
    .await;
    drop(db);
    sqlx::query(sqlx::AssertSqlSafe(format!("drop role if exists \"{owner}\"")))
        .execute(&mut admin)
        .await?;
    result
}

fn restic() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join("restic"))
        .find(|p| p.is_file())
}

/// None when restic is missing outside CI (skip); in CI a missing restic is a broken runner.
fn restic_or_skip() -> Option<PathBuf> {
    let r = restic();
    assert!(
        r.is_some() || std::env::var_os("CI").is_none(),
        "restic is not on PATH: CI must install the version the image ships"
    );
    if r.is_none() {
        eprintln!("skipped: restic not on PATH");
    }
    r
}

struct Env {
    vars: Vec<(String, String)>,
}

fn env_for(s: &Settings, tmp: &Path) -> Env {
    let bin_dir = Path::new(BIN).parent().map(Path::to_path_buf).unwrap_or_default();
    let path = std::env::var("PATH").unwrap_or_default();
    let vars = [
        ("OWNHEALTH_RUN", String::new()),
        ("OWNHEALTH_DATABASE_URL", s.database_url.clone()),
        ("OWNHEALTH_DATA_DIR", s.data_dir.display().to_string()),
        ("OWNHEALTH_ANCHOR_DIR", s.anchor_path().display().to_string()),
        ("OWNHEALTH_KEYRING_DIR", s.keyring_path().display().to_string()),
        ("OWNHEALTH_SECRETS_KEY", s.secrets_key.clone().unwrap_or_default()),
        ("OWNHEALTH_BACKUP_STAGING", tmp.join("staging").display().to_string()),
        ("OWNHEALTH_RESTORE_DIR", tmp.join("restore").display().to_string()),
        ("RESTIC_REPOSITORY", tmp.join("repo").display().to_string()),
        ("RESTIC_PASSWORD", "test-only-password".into()),
        ("RESTIC_CACHE_DIR", tmp.join("cache").display().to_string()),
        ("PATH", format!("{}:{path}", bin_dir.display())),
    ];
    Env {
        vars: vars.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
    }
}

fn run(cmd: impl AsRef<std::ffi::OsStr>, env: &Env, args: &[&str]) -> anyhow::Result<Output> {
    Ok(Command::new(cmd)
        .args(args)
        .envs(env.vars.iter().map(|(k, v)| (k, v)))
        .env_remove("OWNHEALTH_ANCHOR_DIR_FILE")
        .env_remove("OWNHEALTH_KEYRING_DIR_FILE")
        .env_remove("OWNHEALTH_SECRETS_KEY_FILE")
        .output()?)
}

fn script(name: &str, env: &Env) -> anyhow::Result<Output> {
    run(deploy().join(name), env, &[])
}

fn script_with(name: &str, env: &Env, args: &[&str]) -> anyhow::Result<Output> {
    run(deploy().join(name), env, args)
}

/// Put a `restic` first on the env's PATH that appends its arguments to the returned file, one call
/// per line, and then runs the real restic.
fn logged_restic(env: &mut Env, restic: &Path, tmp: &Path) -> anyhow::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp.join("restic-shim");
    std::fs::create_dir_all(&dir)?;
    let log = tmp.join("restic-calls.log");
    let shim = dir.join("restic");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            restic.display()
        ),
    )?;
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))?;
    for (k, v) in env.vars.iter_mut() {
        if k == "PATH" {
            *v = format!("{}:{v}", dir.display());
        }
    }
    Ok(log)
}

/// Put a script named `name` first on the env's PATH, or give the one there another `body`. The body is
/// a file of its own that the script reads: Linux refuses to run a file that is open for writing, and a
/// process another test starts at that moment can hold it open.
fn fake(env: &mut Env, tmp: &Path, name: &str, body: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp.join("fakes");
    std::fs::create_dir_all(&dir)?;
    let (file, source) = (dir.join(name), dir.join(format!("{name}.body")));
    std::fs::write(&source, body)?;
    if !file.exists() {
        std::fs::write(&file, format!("#!/bin/sh\n. '{}'\n", source.display()))?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))?;
    }
    let first = format!("{}:", dir.display());
    for (k, v) in env.vars.iter_mut() {
        if k == "PATH" && !v.starts_with(&first) {
            *v = format!("{first}{v}");
        }
    }
    Ok(())
}

const MAX_AGE: &str = "OWNHEALTH_BACKUP_MAX_AGE_HOURS";

/// restore-test.sh with a maximum age, or with none set whatever the environment of the tests holds.
fn restore_test(env: &Env, max_age: Option<&str>, args: &[&str]) -> anyhow::Result<Output> {
    let mut vars = env.vars.clone();
    vars.push((MAX_AGE.into(), max_age.unwrap_or_default().into()));
    script_with("restore-test.sh", &Env { vars }, args)
}

fn record_file(s: &Settings) -> PathBuf {
    s.data_dir.join("backups").join("restore-test.json")
}

/// What restore-test.sh wrote about its last run; null when it wrote nothing.
fn record(s: &Settings) -> anyhow::Result<Value> {
    let file = record_file(s);
    if !file.exists() {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&std::fs::read(file)?)?)
}

/// The record a successful run left, for the runs that must not leave it standing.
fn plant_verified_record(s: &Settings) -> R {
    let file = record_file(s);
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))?;
    std::fs::write(file, b"{\"state\":\"current\",\"verified\":true}")?;
    Ok(())
}

fn rfc3339(t: chrono::DateTime<chrono::Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// `restic backup` of `dir` as backup.sh runs it, with more arguments.
fn snapshot(restic: &Path, env: &Env, dir: &Path, more: &[&str]) -> R {
    let dir = dir.display().to_string();
    let mut args = vec!["backup", "--quiet", "--host", "ownhealth", "--tag", "ownhealth"];
    args.extend(more);
    args.push(&dir);
    let made = run(restic, env, &args)?;
    assert!(made.status.success(), "{}", text(&made));
    Ok(())
}

/// The names in the folder at `dir`, sorted; none when it is not there.
fn entries(dir: &Path) -> anyhow::Result<Vec<String>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut names = std::fs::read_dir(dir)?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[tokio::test]
async fn backup_then_restore_test_then_restore_into_a_fresh_stack() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());

    let done = script("backup.sh", &env)?;
    assert!(done.status.success(), "{}", text(&done));
    let snaps: Value = serde_json::from_slice(&run(&restic, &env, &["snapshots", "--json"])?.stdout)?;
    assert_eq!(snaps.as_array().map(Vec::len), Some(1));
    assert_eq!(snaps[0]["tags"], serde_json::json!(["ownhealth"]));
    assert!(!tmp.path().join("staging").exists());
    // the profile keys are in the keyring folder, never in the snapshot
    assert!(s.keyring_path().join("keyring.json").is_file());
    let listed = run(&restic, &env, &["ls", "latest"])?;
    assert!(listed.status.success(), "{}", text(&listed));
    let listed = String::from_utf8_lossy(&listed.stdout).to_string();
    assert!(listed.contains("db.dump") && !listed.contains("keyring"), "{listed}");

    let check = script("restore-test.sh", &env)?;
    assert!(check.status.success(), "{}", text(&check));
    let report: Value = serde_json::from_slice(&check.stdout)?;
    assert!(report["ok"] == true && report["profiles"].as_object().map(|p| p.len()) == Some(4));
    assert_eq!(entries(&tmp.path().join("restore"))?, Vec::<String>::new());

    let fresh_db = TestDb::empty().await?;
    let mut fresh = fresh_db.settings(&tmp.path().join("fresh"))?;
    fresh.secrets_key = s.secrets_key.clone(); // the key the backup was made under
    fresh.keyring_dir = Some(s.keyring_path()); // the keyring mount, outside the snapshot
    let mut fresh_env = env_for(&fresh, tmp.path());
    let calls = logged_restic(&mut fresh_env, &restic, tmp.path())?;
    fresh_env.vars.push(("COMPOSE_PROJECT_NAME".into(), "health-b".into()));
    let restored = script("restore.sh", &fresh_env)?;
    assert!(restored.status.success(), "{}", text(&restored));
    // the concrete snapshot "latest" named, for a retry of a restore that stopped
    let short_id = snaps[0]["short_id"].as_str().unwrap_or_default();
    assert_eq!(short_id.len(), 8, "{snaps:#}");
    let said = String::from_utf8_lossy(&restored.stderr).to_string();
    assert!(said.contains(&format!("restoring snapshot {short_id}")), "{said}");
    // the hints name the Compose project, so a retry from a new shell reaches the same stack
    assert!(
        said.contains(&format!(
            "COMPOSE_PROJECT_NAME=health-b ./deploy/restic/restore.sh {short_id}"
        )) && said.contains("COMPOSE_PROJECT_NAME=health-b docker compose up -d"),
        "{said}"
    );
    // restic restored the snapshot the script printed, not whatever "latest" names by then
    let staging = tmp.path().join("staging");
    let calls = std::fs::read_to_string(calls)?;
    let wanted = format!(" {short_id}:{}", staging.display());
    assert!(
        calls.lines().any(|l| l.starts_with("restore ") && l.contains(&wanted)),
        "{calls}"
    );
    assert_eq!(entries(&tmp.path().join("restore"))?, Vec::<String>::new());
    let fresh_report: Value = serde_json::from_slice(&restored.stdout)?;
    assert_eq!(fresh_report["ok"], true);
    let actual: Vec<(String, Value)> = fresh_report["profiles"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(p, r)| (p.clone(), r["actual"].clone()))
        .collect();
    let expected: Vec<(String, Value)> = report["profiles"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(p, r)| (p.clone(), r["expected"].clone()))
        .collect();
    assert_eq!(actual, expected);
    Ok(())
}

/// restore.sh with OWNHEALTH_ALLOW_MISSING_KEYS=1 restores with a keyring copy older than the
/// snapshot: every record comes back, and the report names the profile whose key the copy lacks.
#[tokio::test]
async fn restore_sh_can_go_on_without_the_keys_a_stale_keyring_lacks() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    assert!(script("backup.sh", &env)?.status.success());
    let file = ownhealth_core::keyfile::path(&s);
    let mut ring = ownhealth_core::keyfile::read(&file)?.unwrap_or_default();
    let lost = ring.profiles.keys().next().copied().unwrap_or_default();
    ring.profiles.remove(&lost);
    let stale = tmp.path().join("stale-keyring");
    ownhealth_core::keyfile::write(&stale, &ring)?;
    let fresh_db = TestDb::empty().await?;
    let mut fresh = fresh_db.settings(&tmp.path().join("fresh"))?;
    fresh.secrets_key = s.secrets_key.clone();
    fresh.keyring_dir = Some(stale);
    let mut env = env_for(&fresh, tmp.path());
    env.vars.push(("OWNHEALTH_ALLOW_MISSING_KEYS".into(), "1".into()));
    let restored = script("restore.sh", &env)?;
    assert!(restored.status.success(), "{}", text(&restored));
    let report: Value = serde_json::from_slice(&restored.stdout)?;
    assert_eq!(report["keys"]["missing"], serde_json::json!([lost]), "{report:#}");
    Ok(())
}

/// restore.sh with OWNHEALTH_ALLOW_MISSING_FILES=1 restores a snapshot that lost files, and its retry
/// line names the option.
#[tokio::test]
async fn restore_sh_can_go_on_without_the_files_a_snapshot_lost() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    let staging = tmp.path().join("staging");
    ownhealth_ops::backup(&s, &staging).await?;
    lose_two_files(&staging)?;
    snapshot(&restic, &env, &staging, &[])?;
    let fresh_db = TestDb::empty().await?;
    let mut fresh = fresh_db.settings(&tmp.path().join("fresh"))?;
    fresh.secrets_key = s.secrets_key.clone();
    fresh.keyring_dir = Some(s.keyring_path());
    let mut env = env_for(&fresh, tmp.path());
    env.vars.push((ALLOW_MISSING_FILES.into(), "0".into())); // whatever the environment of the tests sets
    let refused = script("restore.sh", &env)?;
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    env.vars.push((ALLOW_MISSING_FILES.into(), "1".into()));
    let restored = script("restore.sh", &env)?;
    assert!(restored.status.success(), "{}", text(&restored));
    let said = String::from_utf8_lossy(&restored.stderr);
    assert!(said.lines().any(|l| l == INCOMPLETE), "{said}");
    assert!(
        said.contains("OWNHEALTH_ALLOW_MISSING_FILES=1 ./deploy/restic/restore.sh"),
        "{said}"
    );
    Ok(())
}

const ALLOW_MISSING_FILES: &str = "OWNHEALTH_ALLOW_MISSING_FILES";

/// A snapshot of the backup in `staging`, in a repository that is really damaged: restic cannot read the data of
/// `file` any more. The file is saved alone first, so its data has a pack of its own, and one byte of each part of it
/// changes.
fn snapshot_with_unreadable(restic: &Path, env: &Env, repo: &Path, staging: &Path, file: &Path) -> R {
    use std::os::unix::fs::PermissionsExt;
    let alone = run(restic, env, &["backup", "--quiet", &file.display().to_string()])?;
    assert!(alone.status.success(), "{}", text(&alone));
    let listed = run(restic, env, &["list", "index"])?;
    assert!(listed.status.success(), "{}", text(&listed));
    let mut damaged = 0;
    for index in String::from_utf8(listed.stdout)?.split_whitespace() {
        let index: Value = serde_json::from_slice(&run(restic, env, &["cat", "index", index])?.stdout)?;
        for pack in index["packs"].as_array().into_iter().flatten() {
            if pack["blobs"][0]["type"] != "data" {
                continue;
            }
            let id = pack["id"].as_str().unwrap_or_default();
            let path = repo.join("data").join(&id[..2]).join(id);
            let mut bytes = std::fs::read(&path)?;
            for blob in pack["blobs"].as_array().into_iter().flatten() {
                let start = blob["offset"].as_u64().unwrap_or_default() as usize; // 16 bytes of nonce, then the data
                bytes[start + 20] ^= 1;
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?; // stored read-only
            std::fs::write(&path, bytes)?;
            damaged += 1;
        }
    }
    assert!(damaged > 0, "no pack of {} was found", file.display());
    snapshot(restic, env, staging, &[])
}

const NO_DUMP: &str = "restic cannot read the database dump or the manifest of snapshot";

/// Make the backup in `staging` one from before the manifest had the hash of the dump.
fn without_dump_hash(staging: &Path) -> R {
    let path = staging.join("manifest.json");
    let mut m: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let hash = m.as_object_mut().and_then(|m| m.shift_remove("dump_sha256"));
    assert!(hash.is_some_and(|h| h.is_string()));
    Ok(std::fs::write(&path, serde_json::to_vec(&m)?)?)
}

/// How often restic was asked to restore, by the calls that a test wrote down one per line.
fn restores(calls: &Path) -> anyhow::Result<usize> {
    let calls = std::fs::read_to_string(calls)?;
    Ok(calls.lines().filter(|l| l.split(' ').next() == Some("restore")).count())
}

/// The number of tables in a target. A restore that loaded nothing leaves none.
async fn tables(db: &TestDb) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("select count(*) from pg_tables where schemaname = 'public'")
            .fetch_one(&db.pool)
            .await?,
    )
}

/// The restic repository itself is damaged, so restic fails to read one file of the snapshot. Without the option
/// nothing is loaded. With it restic runs again, everything else comes back, the report names exactly that file,
/// and the end says that the restore is incomplete.
#[tokio::test]
async fn restore_sh_goes_on_without_a_file_restic_cannot_read() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    let staging = tmp.path().join("staging");
    ownhealth_ops::backup(&s, &staging).await?;
    without_dump_hash(&staging)?;
    let whole = ownhealth_core::blobs::tree_files(&staging.join("blobs"))?;
    let (unreadable, path) = whole.first_key_value().expect("a file in the backup");
    snapshot_with_unreadable(&restic, &env, &tmp.path().join("repo"), &staging, path)?;
    let fresh_db = TestDb::empty().await?;
    let mut fresh = fresh_db.settings(&tmp.path().join("fresh"))?;
    fresh.secrets_key = s.secrets_key.clone();
    fresh.keyring_dir = Some(s.keyring_path());
    let mut env = env_for(&fresh, tmp.path());
    let calls = logged_restic(&mut env, &restic, tmp.path())?;

    env.vars.push((ALLOW_MISSING_FILES.into(), "0".into()));
    let refused = script("restore.sh", &env)?;
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert_eq!(tables(&fresh_db).await?, 0);
    assert!(ownhealth_core::blobs::tree_files(&fresh.blobs_path())?.is_empty());
    assert_eq!(restores(&calls)?, 1);

    env.vars.push((ALLOW_MISSING_FILES.into(), "1".into()));
    let restored = script("restore.sh", &env)?;
    assert!(restored.status.success(), "{}", text(&restored));
    assert_eq!(
        restores(&calls)?,
        4,
        "twice for all, then once for the dump and the manifest"
    );
    let report: Value = serde_json::from_slice(&restored.stdout)?;
    let left_out = report["blobs"]["left_out"].as_array().cloned().unwrap_or_default();
    let named: Vec<&str> = left_out.iter().filter_map(|f| f["blob"].as_str()).collect();
    assert_eq!(named, [unreadable], "{report:#}");
    let placed = ownhealth_core::blobs::tree_files(&fresh.blobs_path())?;
    assert_eq!(
        placed.keys().collect::<Vec<_>>(),
        whole.keys().filter(|key| *key != unreadable).collect::<Vec<_>>()
    );
    let said = String::from_utf8_lossy(&restored.stderr);
    for part in [
        "restic could not read everything in snapshot",
        "This restore is incomplete, because you chose --allow-missing-files.",
        "restored WITHOUT the files named above, so this install is incomplete",
        "OWNHEALTH_ALLOW_MISSING_FILES=1 ./deploy/restic/restore.sh",
    ] {
        assert!(said.contains(part), "{part:?} is not in: {said}");
    }
    assert!(!said.contains("restored; start the app"), "{said}");
    assert_eq!(entries(&tmp.path().join("restore"))?, Vec::<String>::new());
    Ok(())
}

/// restic cannot read part of the database dump. The backup is one from before the manifest had the hash of the dump,
/// and the unreadable part lies behind the end of the dump, where `pg_restore` does not look: only restic knows of
/// it. The option does not go on, and nothing is loaded.
#[tokio::test]
async fn restore_sh_stops_when_restic_cannot_read_the_dump() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    let staging = tmp.path().join("staging");
    ownhealth_ops::backup(&s, &staging).await?;
    without_dump_hash(&staging)?;
    // restic cuts a file into parts of 8 MiB at most, so one part of this end is the same in both files
    let end = vec![b'x'; 17 << 20];
    let alone = tmp.path().join("end-of-the-dump");
    std::fs::write(&alone, &end)?;
    let mut dump = std::fs::OpenOptions::new().append(true).open(staging.join("db.dump"))?;
    std::io::Write::write_all(&mut dump, &end)?;
    drop(dump);
    snapshot_with_unreadable(&restic, &env, &tmp.path().join("repo"), &staging, &alone)?;
    let fresh_db = TestDb::empty().await?;
    let mut fresh = fresh_db.settings(&tmp.path().join("fresh"))?;
    fresh.secrets_key = s.secrets_key.clone();
    fresh.keyring_dir = Some(s.keyring_path());
    let mut env = env_for(&fresh, tmp.path());
    env.vars.push((ALLOW_MISSING_FILES.into(), "1".into()));
    let refused = script("restore.sh", &env)?;
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(said.contains(NO_DUMP), "{said}");
    assert_eq!(tables(&fresh_db).await?, 0);
    assert!(ownhealth_core::blobs::tree_files(&fresh.blobs_path())?.is_empty());
    assert_eq!(entries(&tmp.path().join("restore"))?, Vec::<String>::new());
    Ok(())
}

/// A snapshot without a dump, and a document that restic cannot read: asked for the dump alone, restic finds
/// nothing and exits with 0. The script sees that the file did not arrive, and starts no restore.
#[tokio::test]
async fn restore_sh_stops_when_the_dump_does_not_arrive() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    let staging = tmp.path().join("staging");
    ownhealth_ops::backup(&s, &staging).await?;
    std::fs::remove_file(staging.join("db.dump"))?;
    let files = ownhealth_core::blobs::tree_files(&staging.join("blobs"))?;
    let (_, path) = files.first_key_value().expect("a file in the backup");
    snapshot_with_unreadable(&restic, &env, &tmp.path().join("repo"), &staging, path)?;
    let mut env = env;
    env.vars.push((ALLOW_MISSING_FILES.into(), "1".into()));
    fake(
        &mut env,
        tmp.path(),
        "ownhealth",
        "echo a restore was started >&2\nexit 1\n",
    )?;
    let refused = script("restore.sh", &env)?;
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        said.contains(NO_DUMP) && !said.contains("a restore was started"),
        "{said}"
    );
    Ok(())
}

/// A short outage does not turn into an incomplete restore: the second try brings every file. An exit code other
/// than 1 says that restic did not get to the files at all, so it stops at once, with the option too.
#[tokio::test]
async fn restore_sh_tries_restic_once_more_and_stops_on_every_other_code() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    assert!(script("backup.sh", &env)?.status.success());
    let fresh_db = TestDb::empty().await?;
    let mut fresh = fresh_db.settings(&tmp.path().join("fresh"))?;
    fresh.secrets_key = s.secrets_key.clone();
    fresh.keyring_dir = Some(s.keyring_path());
    let mut env = env_for(&fresh, tmp.path());
    env.vars.push((ALLOW_MISSING_FILES.into(), "1".into()));
    for (code, calls) in [(11, 1), (1, 2)] {
        let log = tmp.path().join(format!("restores-{code}"));
        let body = format!(
            "if [ \"$1\" = restore ]; then\n  echo restore >> '{log}'\n  \
             if [ $(wc -l < '{log}') -eq 1 ]; then exit {code}; fi\nfi\nexec '{real}' \"$@\"\n",
            log = log.display(),
            real = restic.display()
        );
        fake(&mut env, tmp.path(), "restic", &body)?;
        let done = script("restore.sh", &env)?;
        assert_eq!(restores(&log)?, calls, "exit code {code}: {}", text(&done));
        if code != 1 {
            assert_eq!(done.status.code(), Some(code), "{}", text(&done));
            assert_eq!(tables(&fresh_db).await?, 0);
            continue;
        }
        assert!(done.status.success(), "{}", text(&done));
        let report: Value = serde_json::from_slice(&done.stdout)?;
        assert_eq!(report["blobs"]["left_out"], serde_json::json!([]), "{report:#}");
        assert!(!text(&done).contains("incomplete"), "{}", text(&done));
    }
    Ok(())
}

#[tokio::test]
async fn restore_test_fails_when_the_latest_snapshot_does_not_match_its_manifest() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    let staging = tmp.path().join("staging");
    ownhealth_ops::backup(&s, &staging).await?;
    let path = staging.join("manifest.json");
    let mut m: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let pid = m["state_hash"]
        .as_object()
        .and_then(|o| o.keys().next().cloned())
        .unwrap_or_default();
    m["state_hash"][&pid] = Value::String(format!("sha256:{}", "0".repeat(64)));
    std::fs::write(&path, serde_json::to_vec(&m)?)?;
    let staging_arg = staging.display().to_string();
    let tag = [
        "backup",
        "--host",
        "ownhealth",
        "--tag",
        "ownhealth",
        "--quiet",
        staging_arg.as_str(),
    ];
    assert!(run(&restic, &env, &tag)?.status.success());

    // a snapshot this fresh does not make a failed check pass, and the record of an older run goes
    plant_verified_record(&s)?;
    let check = restore_test(&env, Some("26"), &[])?;
    assert_eq!(check.status.code(), Some(1), "{}", text(&check));
    let report: Value = serde_json::from_slice(&check.stdout)?;
    assert_eq!(report["ok"], false);
    assert!(String::from_utf8_lossy(&check.stderr).contains("FAILED"));
    let rec = record(&s)?;
    assert_eq!(rec["state"], "failed", "{rec:#}");
    assert_eq!(rec["verified"], false, "{rec:#}");
    assert!(
        rec["snapshot_time"].is_string() && rec["restore_finished_at"].is_null(),
        "{rec:#}"
    );
    Ok(())
}

/// The age of the snapshot is reported apart from the time the restore took. Only a verified restore
/// of a snapshot within the maximum age says that the backup is current: an older one and one from the
/// future exit 3. With no maximum age set the exit code stays 0 and nothing says "current".
#[tokio::test]
async fn restore_test_says_if_the_restored_snapshot_is_recent_enough() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    let staging = tmp.path().join("staging");
    ownhealth_ops::backup(&s, &staging).await?;

    // three days old, on a clock 5:30 ahead of UTC: restic prints the offset
    let mut india = env_for(&s, tmp.path());
    india.vars.push(("TZ".into(), "Asia/Kolkata".into()));
    let taken = chrono::Utc::now() - chrono::Duration::days(3);
    let local = (taken + chrono::Duration::minutes(330))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    snapshot(&restic, &india, &staging, &["--time", &local])?;
    let check = restore_test(&env, Some("26"), &[])?;
    assert_eq!(check.status.code(), Some(3), "{}", text(&check));
    assert!(
        text(&check).contains("restore test NOT CURRENT") && !text(&check).contains("restore test passed"),
        "{}",
        text(&check)
    );
    let rec = record(&s)?;
    assert_eq!(rec["state"], "overdue", "{rec:#}");
    assert_eq!(rec["verified"], true, "{rec:#}");
    assert_eq!(rec["max_age_hours"], 26, "{rec:#}");
    assert_eq!(
        rec["snapshot_time"],
        rfc3339(taken),
        "a difference of 5:30 hours means restic did not find the zone Asia/Kolkata: install tzdata. {rec:#}"
    );
    let age = rec["snapshot_age_seconds"].as_i64().unwrap_or_default();
    let took = rec["restore_seconds"].as_i64().unwrap_or(i64::MAX);
    assert!((259_200..262_800).contains(&age), "{rec:#}");
    assert!((0..3_600).contains(&took), "{rec:#}");
    let finished = rec["restore_finished_at"].as_str().unwrap_or_default();
    let finished = chrono::DateTime::parse_from_rfc3339(finished)?.timestamp();
    assert_eq!(finished - age - took, taken.timestamp(), "{rec:#}");

    let check = restore_test(&env, None, &[])?;
    assert_eq!(check.status.code(), Some(0), "{}", text(&check));
    assert!(text(&check).contains("restore test passed"), "{}", text(&check));
    let rec = record(&s)?;
    assert_eq!(rec["state"], "no_schedule", "{rec:#}");
    assert_eq!(rec["verified"], true, "{rec:#}");

    // the snapshot restic makes now has nanoseconds
    snapshot(&restic, &env, &staging, &[])?;
    let check = restore_test(&env, Some("26"), &[])?;
    assert_eq!(check.status.code(), Some(0), "{}", text(&check));
    assert!(text(&check).contains("restore test passed"), "{}", text(&check));
    let rec = record(&s)?;
    assert_eq!(rec["state"], "current", "{rec:#}");
    assert_eq!(rec["verified"], true, "{rec:#}");

    let ahead = (chrono::Local::now() + chrono::Duration::days(2))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    snapshot(&restic, &env, &staging, &["--time", &ahead])?;
    let check = restore_test(&env, Some("26"), &[])?;
    assert_eq!(check.status.code(), Some(3), "{}", text(&check));
    let rec = record(&s)?;
    assert_eq!(rec["state"], "future", "{rec:#}");
    assert_eq!(rec["verified"], true, "{rec:#}");
    Ok(())
}

/// A backup that lands while the check runs changes neither the snapshot that is restored nor the
/// time that is reported. The later snapshot here does not restore, so mixing the two fails.
#[tokio::test]
async fn restore_test_keeps_the_snapshot_it_started_with() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let mut env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    assert!(script("backup.sh", &env)?.status.success());
    let list = ["snapshots", "--json"];
    let before: Value = serde_json::from_slice(&run(&restic, &env, &list)?.stdout)?;
    let staging = tmp.path().join("staging");
    fake(
        &mut env,
        tmp.path(),
        "restic",
        &format!(
            "if [ \"$1\" = restore ]; then\n  mkdir -p '{dir}' && echo '{{}}' > '{dir}/manifest.json'\n  \
             '{real}' backup --quiet --host ownhealth --tag ownhealth '{dir}' >&2 || exit 9\nfi\n\
             exec '{real}' \"$@\"\n",
            dir = staging.display(),
            real = restic.display()
        ),
    )?;
    let check = restore_test(&env, Some("26"), &[])?;
    let after: Value = serde_json::from_slice(&run(&restic, &env, &list)?.stdout)?;
    assert_eq!(after.as_array().map(Vec::len), Some(2), "{}", text(&check));
    assert_eq!(check.status.code(), Some(0), "{}", text(&check));
    let rec = record(&s)?;
    assert_eq!(rec["state"], "current", "{rec:#}");
    assert_eq!(rec["snapshot_id"], before[0]["id"], "{rec:#}");
    Ok(())
}

/// No backup is a state of its own, with exit code 1: in an empty repository, and for the id of a
/// snapshot that is not OwnHealth's (restic ignores the host and the tag for an explicit id).
#[tokio::test]
async fn restore_test_says_when_there_is_no_backup() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let db = TestDb::empty().await?;
    let s = db.settings(&tmp.path().join("live"))?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&other)?;
    std::fs::write(other.join("manifest.json"), b"{}")?;
    let other_arg = other.display().to_string();
    let args = [
        "backup",
        "--quiet",
        "--host",
        "otherbox",
        "--tag",
        "ownhealth",
        other_arg.as_str(),
    ];
    assert!(run(&restic, &env, &args)?.status.success());
    let snaps: Value = serde_json::from_slice(&run(&restic, &env, &["snapshots", "--json"])?.stdout)?;
    let id = snaps[0]["short_id"].as_str().unwrap_or_default().to_string();
    assert_eq!(id.len(), 8, "{snaps:#}");
    let latest: &[&str] = &[];
    for args in [latest, &[id.as_str()]] {
        plant_verified_record(&s)?;
        let check = restore_test(&env, Some("26"), args)?;
        assert_eq!(check.status.code(), Some(1), "{args:?}: {}", text(&check));
        let rec = record(&s)?;
        assert_eq!(rec["state"], "missing", "{args:?}: {}", text(&check));
        assert_eq!(rec["verified"], false, "{args:?}: {rec:#}");
    }
    Ok(())
}

/// restic prints a snapshot's time with nanoseconds and the offset of the machine that made it. The
/// record holds it in UTC. A setting that is no number of hours, and a restic that cannot list, stop
/// the run, and no run shows the result of an older one, not even while it is still checking. Of two
/// runs that overlap, the later one owns the record. restic and ownhealth are fakes here: the other tests run the real ones.
#[tokio::test]
async fn restore_test_reads_restics_times_and_never_leaves_an_older_result() -> R {
    let tmp = tempfile::tempdir()?;
    let db = TestDb::empty().await?;
    let s = db.settings(&tmp.path().join("live"))?;
    let mut env = env_for(&s, tmp.path());
    let listing = |time: &str| {
        format!(
            "[ \"$1\" = snapshots ] || exit 0\n\
             echo '[{{\"time\":\"{time}\",\"tree\":\"aa\",\"paths\":[\"/data\"],\"hostname\":\"ownhealth\",\
             \"tags\":[\"batch[1]\",\"ownhealth\"],\"summary\":{{\"backup_start\":\"2001-01-01T00:00:00Z\"}},\
             \"id\":\"4be1a2c3d4\",\"short_id\":\"4be1a2c3\"}}]'\n"
        )
    };
    let during = tmp.path().join("during.json");
    let copies = format!("cp '{}' '{}'\n", record_file(&s).display(), during.display());
    fake(&mut env, tmp.path(), "ownhealth", &copies)?;
    for (printed, utc) in [
        ("2024-02-29T23:30:00.123456789-03:00", "2024-03-01T02:30:00Z"),
        ("2025-01-01T03:00:00.999999999+05:30", "2024-12-31T21:30:00Z"),
        ("2025-08-09T08:09:08Z", "2025-08-09T08:09:08Z"),
    ] {
        plant_verified_record(&s)?;
        fake(&mut env, tmp.path(), "restic", &listing(printed))?;
        let check = restore_test(&env, Some("26"), &[])?;
        assert_eq!(check.status.code(), Some(3), "{printed}: {}", text(&check));
        let rec = record(&s)?;
        assert_eq!(rec["state"], "overdue", "{printed}: {rec:#}");
        assert_eq!(rec["snapshot_time"], utc, "{printed}: {rec:#}");
        let running: Value = serde_json::from_slice(&std::fs::read(&during)?)?;
        assert_eq!(running["state"], "running", "{printed}: {running:#}");
        assert_eq!(running["verified"], false, "{printed}: {running:#}");
    }
    for wrong in ["0", "026", "1d", "-1", "1 2"] {
        plant_verified_record(&s)?;
        let check = restore_test(&env, Some(wrong), &[])?;
        assert_eq!(check.status.code(), Some(1), "{wrong}: {}", text(&check));
        assert!(text(&check).contains(MAX_AGE), "{wrong}: {}", text(&check));
        let rec = record(&s)?;
        assert_eq!(rec["state"], "failed", "{wrong}: {rec:#}");
        assert_eq!(rec["verified"], false, "{wrong}: {rec:#}");
    }
    // restic's own exit code goes on, except 3, which says that the restore works
    for (code, exits) in [(12, 12), (3, 1)] {
        plant_verified_record(&s)?;
        fake(&mut env, tmp.path(), "restic", &format!("exit {code}\n"))?;
        let check = restore_test(&env, Some("26"), &[])?;
        assert_eq!(check.status.code(), Some(exits), "{}", text(&check));
        let rec = record(&s)?;
        assert_eq!(rec["state"], "failed", "{code}: {rec:#}");
        assert_eq!(rec["verified"], false, "{code}: {rec:#}");
    }
    // a run that starts while this one checks owns the record, even when it is stopped at once
    let owned = |second: i64| format!("{{\"run\":\"run-{second}-1\",\"state\":\"running\",\"verified\":false}}");
    let later = owned(chrono::Utc::now().timestamp() + 30);
    let starts = format!("echo '{later}' > '{}'\n", record_file(&s).display());
    fake(&mut env, tmp.path(), "ownhealth", &starts)?;
    fake(&mut env, tmp.path(), "restic", &listing("2025-08-09T08:09:08Z"))?;
    let check = restore_test(&env, None, &[])?;
    assert_eq!(check.status.code(), Some(0), "{}", text(&check));
    let kept: Value = serde_json::from_str(&later)?;
    assert_eq!(record(&s)?, kept, "{}", text(&check));
    // and so when the later one was first with its record: this one never takes it
    fake(&mut env, tmp.path(), "ownhealth", "exit 0\n")?;
    let check = restore_test(&env, None, &[])?;
    assert_eq!(check.status.code(), Some(0), "{}", text(&check));
    assert_eq!(record(&s)?, kept, "{}", text(&check));
    // a record from a clock that was days ahead does not stay for ever
    std::fs::write(record_file(&s), owned(chrono::Utc::now().timestamp() + 200_000))?;
    let check = restore_test(&env, None, &[])?;
    assert_eq!(record(&s)?["state"], "no_schedule", "{}", text(&check));
    // a clock that is set back during the check makes the age wrong, so nothing may say "current"
    plant_verified_record(&s)?;
    let back = tmp.path().join("clock-set-back");
    fake(
        &mut env,
        tmp.path(),
        "ownhealth",
        &format!(": > '{}'\n", back.display()),
    )?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    fake(&mut env, tmp.path(), "restic", &listing(&now))?;
    let clock = format!(
        "if [ \"$*\" = +%s ] && [ -e '{}' ]; then echo $(($(/bin/date +%s) - 600)); else exec /bin/date \"$@\"; fi\n",
        back.display()
    );
    fake(&mut env, tmp.path(), "date", &clock)?;
    let check = restore_test(&env, Some("26"), &[])?;
    assert_eq!(check.status.code(), Some(1), "{}", text(&check));
    assert!(text(&check).contains("the clock was set back"), "{}", text(&check));
    assert_eq!(record(&s)?["verified"], false, "{}", text(&check));
    let left = entries(&s.data_dir.join("backups"))?;
    assert_eq!(left, ["restore-test.json"]);
    Ok(())
}

/// restore-test.sh restores into a folder of its own under OWNHEALTH_RESTORE_DIR. A second run
/// never deletes the archive another run's check is reading, and the folder of a run that stopped
/// a day ago or more goes, with every other leftover, dotfiles too. restore.sh removes only its own
/// folder there, so a restore test that runs meanwhile keeps its archive.
#[tokio::test]
async fn restore_test_leaves_another_runs_folder_alone() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    assert!(script("backup.sh", &env)?.status.success());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let base = tmp.path().join("restore");
    let running = format!("run-{now}-1");
    let stopped = format!("run-{}-2", now - 2 * 86_400);
    for name in [&running, &stopped] {
        std::fs::create_dir_all(base.join(name))?;
        std::fs::write(base.join(name).join("manifest.json"), b"{}")?;
    }
    // what a stopped 0.4.0 run left: it restored straight into the folder
    std::fs::create_dir_all(base.join("blobs"))?;
    std::fs::write(base.join("blobs").join("ab"), b"x")?;
    std::fs::write(base.join("db.dump"), b"x")?;
    std::fs::write(base.join("manifest.json"), b"{}")?;
    // a dotfile and a name with two leading dots: the sweep's two hidden-name globs
    std::fs::write(base.join(".left"), b"x")?;
    std::fs::write(base.join("..left"), b"x")?;
    let check = script("restore-test.sh", &env)?;
    assert!(check.status.success(), "{}", text(&check));
    assert_eq!(entries(&base)?, std::slice::from_ref(&running), "{}", text(&check));

    let fresh_db = TestDb::empty().await?;
    let mut fresh = fresh_db.settings(&tmp.path().join("fresh"))?;
    fresh.secrets_key = s.secrets_key.clone();
    fresh.keyring_dir = Some(s.keyring_path());
    let restored = script("restore.sh", &env_for(&fresh, tmp.path()))?;
    assert!(restored.status.success(), "{}", text(&restored));
    assert_eq!(entries(&base)?, [running], "{}", text(&restored));
    Ok(())
}

/// A restic restore that fails after it wrote part of the snapshot leaves no run folder behind, so a
/// retry within a day does not restore a second copy beside the first.
#[tokio::test]
async fn restore_test_removes_its_folder_when_the_restic_restore_fails() -> R {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir()?;
    let db = TestDb::empty().await?;
    let s = db.settings(&tmp.path().join("live"))?;
    let mut env = env_for(&s, tmp.path());
    let dir = tmp.path().join("restic-fails");
    std::fs::create_dir_all(&dir)?;
    let shim = dir.join("restic");
    std::fs::write(
        &shim,
        "#!/bin/sh\nif [ \"$1\" = snapshots ]; then\n  echo '[{\"time\":\"2026-12-25T10:11:12.123456789Z\",\"hostname\":\"ownhealth\",\"tags\":[\"ownhealth\"],\"id\":\"4be1a2c3d4\"}]'\n  exit 0\nfi\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = --target ]; then mkdir -p \"$2\" && echo part > \"$2/db.dump\"; fi\n  shift\ndone\necho 'restic: no space left on device' >&2\nexit 1\n",
    )?;
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))?;
    for (k, v) in env.vars.iter_mut() {
        if k == "PATH" {
            *v = format!("{}:{v}", dir.display());
        }
    }
    plant_verified_record(&s)?;
    let check = script("restore-test.sh", &env)?;
    assert_eq!(check.status.code(), Some(1), "{}", text(&check));
    assert!(text(&check).contains("no space left"), "{}", text(&check));
    assert_eq!(
        entries(&tmp.path().join("restore"))?,
        Vec::<String>::new(),
        "{}",
        text(&check)
    );
    let rec = record(&s)?;
    assert_eq!(rec["state"], "failed", "{rec:#}");
    assert_eq!(rec["verified"], false, "{rec:#}");
    Ok(())
}

/// restore.sh passes on restic's own error instead of claiming that no snapshot matched, and
/// refuses an explicit id of a snapshot without host ownhealth and tag ownhealth (restic ignores
/// both filters for an explicit id).
#[tokio::test]
async fn restore_sh_reports_restics_error_and_checks_host_and_tag() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    assert!(script("backup.sh", &env)?.status.success());
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&other)?;
    std::fs::write(other.join("manifest.json"), b"{}")?;
    let other_arg = other.display().to_string();
    for (host, tag) in [("otherbox", "ownhealth"), ("ownhealth", "other")] {
        let args = ["backup", "--quiet", "--host", host, "--tag", tag, other_arg.as_str()];
        let made = run(&restic, &env, &args)?;
        assert!(made.status.success(), "{}", text(&made));
        let listed = run(&restic, &env, &["snapshots", "--json", "--host", host, "--tag", tag])?;
        let snaps: Value = serde_json::from_slice(&listed.stdout)?;
        let id = snaps[0]["short_id"].as_str().unwrap_or_default().to_string();
        assert_eq!(id.len(), 8, "{snaps:#}");
        let done = script_with("restore.sh", &env, &[&id])?;
        let said = text(&done);
        assert_eq!(done.status.code(), Some(1), "{said}");
        assert!(
            said.contains(&format!(
                "{id} is not one snapshot with host ownhealth and tag ownhealth"
            )) && !said.contains("restoring snapshot"),
            "{host} {tag}: {said}"
        );
    }
    let mut wrong = env_for(&s, tmp.path());
    for (k, v) in wrong.vars.iter_mut() {
        if k == "RESTIC_PASSWORD" {
            *v = "not-the-password".into();
        }
    }
    let done = script("restore.sh", &wrong)?;
    let said = text(&done);
    assert_eq!(done.status.code(), Some(1), "{said}");
    assert!(
        said.contains("restic could not list snapshot latest") && !said.contains("is not one snapshot"),
        "{said}"
    );
    Ok(())
}

#[tokio::test]
async fn restore_refuses_a_stack_that_already_has_data() -> R {
    let Some(restic) = restic_or_skip() else { return Ok(()) };
    let tmp = tempfile::tempdir()?;
    let (_db, s) = seeded(tmp.path()).await?;
    let env = env_for(&s, tmp.path());
    assert!(run(&restic, &env, &["init", "--quiet"])?.status.success());
    assert!(script("backup.sh", &env)?.status.success());
    let done = script("restore.sh", &env)?;
    assert!(
        !done.status.success() && String::from_utf8_lossy(&done.stderr).contains("not empty"),
        "{}",
        text(&done)
    );
    Ok(())
}
