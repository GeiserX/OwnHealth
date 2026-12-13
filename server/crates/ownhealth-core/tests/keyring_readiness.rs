//! Exercise readiness with a fresh process and without changing the limits of the test runner.

use std::fs;

use ownhealth_core::{config::Settings, keyfile::check_ready};

#[test]
fn a_stale_probe_from_a_previous_process_does_not_break_readiness() -> anyhow::Result<()> {
    let data = tempfile::tempdir()?;
    let dir = data.path().join("keyring");
    let settings = Settings {
        data_dir: data.path().to_owned(),
        keyring_dir: Some(dir.clone()),
        ..Settings::default()
    };
    // Startup used sequence 0. A restarted container can have the same PID as the last one.
    check_ready(&settings)?;
    let stale = dir.join(format!(".keyring.probe.{}.1", std::process::id()));
    fs::write(&stale, "previous probe")?;
    let ready = check_ready(&settings);
    assert_eq!(fs::read_to_string(stale)?, "previous probe");
    ready?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_probe_that_can_create_but_cannot_write_is_not_ready() -> anyhow::Result<()> {
    // Ignore SIGXFSZ so a write over the limit returns EFBIG in the child.
    const CHILD: &str = "OWNHEALTH_TEST_ZERO_FILE_LIMIT";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", r#"trap '' XFSZ && ulimit -f 0 && exec "$@""#, "sh"])
            .arg(std::env::current_exe()?)
            .arg("--exact")
            .arg(std::thread::current().name().expect("test name"))
            .env(CHILD, "1")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let data = tempfile::tempdir()?;
    let dir = data.path().join("keyring");
    let settings = Settings {
        data_dir: data.path().to_owned(),
        keyring_dir: Some(dir.clone()),
        ..Settings::default()
    };
    let why = check_ready(&settings)
        .expect_err("a zero-byte file limit must fail readiness")
        .0;
    assert!(why.contains("cannot write the keyring"), "{why}");
    assert!(dir.join(".keyring.lock").exists());
    assert_eq!(fs::read_dir(dir)?.count(), 1);
    Ok(())
}
