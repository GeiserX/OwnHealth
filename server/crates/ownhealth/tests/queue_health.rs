//! `ownhealth queue-health`: the binary reads the queue of its database, prints a table or JSON, and its
//! exit code says whether someone has to look. The states themselves are in ownhealth-core's
//! `tests/queue_health.rs`.

use std::path::Path;
use std::process::{Command, Output};

use ownhealth_core::jobs::{EnqueueOptions, enqueue};
use ownhealth_core::queue_health::State;
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};

type R = anyhow::Result<()>;

/// The command with no secrets key: it opens no file, so it runs where the key is not set.
fn queue_health(db: &TestDb, dir: &Path, args: &[&str]) -> anyhow::Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_ownhealth"))
        .arg("queue-health")
        .args(args)
        .env("OWNHEALTH_DATABASE_URL", &db.url)
        .env("OWNHEALTH_DATA_DIR", dir)
        .env_remove("OWNHEALTH_DATABASE_URL_FILE")
        .env_remove("OWNHEALTH_DB_PASSWORD")
        .env_remove("OWNHEALTH_DB_PASSWORD_FILE")
        .env_remove("OWNHEALTH_SECRETS_KEY")
        .env_remove("OWNHEALTH_SECRETS_KEY_FILE")
        .output()?)
}

#[tokio::test]
async fn the_command_prints_the_states_and_exits_1_only_when_someone_has_to_look() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let mut c = db.pool.acquire().await?;
    // whatever jobs a fresh database queued for itself are not this test's
    sqlx::query("delete from job").execute(&mut *c).await?;

    let out = queue_health(&db, dir.path(), &[])?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(String::from_utf8(out.stdout)?, "state: idle\nno jobs\n");

    // a kind the binary registers keeps its name, and one it does not know becomes `other`
    let due = |minutes| EnqueueOptions {
        run_after: Some(chrono::Utc::now() - chrono::Duration::minutes(minutes)),
        ..EnqueueOptions::default()
    };
    enqueue(&mut c, "state.rebuild", &json!({}), due(1)).await?;
    let out = queue_health(&db, dir.path(), &["--json"])?;
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!((&v["ok"], &v["state"]), (&json!(true), &json!("working")), "{v:#}");
    assert_eq!(v["kinds"][0]["kind"], "state.rebuild", "{v:#}");

    enqueue(&mut c, "made-up-kind", &json!({}), due(20)).await?;
    let out = queue_health(&db, dir.path(), &["--json"])?;
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!((&v["ok"], &v["state"]), (&json!(false), &json!("stalled")), "{v:#}");
    assert_eq!(v["kinds"][0]["kind"], "other", "{v:#}");
    let out = queue_health(&db, dir.path(), &[])?;
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8(out.stdout)?;
    assert!(text.starts_with("state: stalled\n") && text.contains("other"), "{text}");
    assert!(!text.contains("made-up-kind"), "{text}");
    Ok(())
}

/// The check reads the database alone. It creates no folder, and it answers when the data folder cannot be
/// created: a server with a full or missing disk is when somebody asks.
#[tokio::test]
async fn the_command_needs_no_data_folder() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let missing = dir.path().join("missing");
    let file = dir.path().join("file");
    std::fs::write(&file, "synthetic")?;
    // a folder below a file can be created by nobody, not by root either
    for data in [&missing, &file.join("data")] {
        let out = queue_health(&db, data, &["--json"])?;
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        let v: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(v["ok"], json!(true), "{v:#}");
    }
    assert!(!missing.exists(), "the check created the data folder");
    Ok(())
}

#[tokio::test]
async fn a_database_with_no_schema_is_refused() -> R {
    let db = TestDb::empty().await?;
    let dir = tempfile::tempdir()?;
    let out = queue_health(&db, dir.path(), &[])?;
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("run `ownhealth migrate` first"), "{stderr}");
    Ok(())
}

/// An older program does not know what a newer schema means, so it says that and judges nothing.
#[tokio::test]
async fn a_database_newer_than_the_program_is_refused() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    sqlx::query("insert into schema_migrations (version, name, checksum) values (9999, 'future', 'synthetic')")
        .execute(&db.pool)
        .await?;
    let out = queue_health(&db, dir.path(), &["--json"])?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("the schema is newer than the code"), "{stderr}");
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    Ok(())
}

/// The guide in deploy/README.md has one row per state, most urgent first, as the command ranks them.
#[test]
fn the_guide_lists_every_state_in_order_of_precedence() -> R {
    let readme = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../deploy/README.md"))?;
    let (_, section) = readme
        .split_once("## Checking the job queue")
        .ok_or_else(|| anyhow::anyhow!("deploy/README.md has no section on the job queue"))?;
    let section = section.split("\n## ").next().unwrap_or_default();
    let listed: Vec<&str> = section
        .lines()
        .filter_map(|l| l.strip_prefix("| `")?.split('`').next())
        .collect();
    let mut states = State::ALL.map(State::name);
    states.reverse();
    assert_eq!(listed, states);
    Ok(())
}
