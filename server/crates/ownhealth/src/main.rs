//! `ownhealth serve | migrate | demo-seed | worker | healthcheck | backup | restore | verify-restore |
//! clinvar-diff | seal-legacy | partition | queue-health`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use ownhealth::app;
use ownhealth_core::config::Settings;
use ownhealth_core::{Runtime, demo, jobs, migrate, queue_health};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Parser)]
#[command(name = "ownhealth", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the web app, MCP server and job loop. Needs OWNHEALTH_DATABASE_URL and OWNHEALTH_SECRET_KEY.
    /// Every command but migrate, healthcheck, partition and queue-health also needs OWNHEALTH_SECRETS_KEY.
    Serve,
    /// Apply pending database migrations. Needs OWNHEALTH_DATABASE_URL.
    Migrate,
    /// Load the synthetic Rivera family. Needs OWNHEALTH_DATABASE_URL.
    DemoSeed {
        /// Seed even if the demo household exists.
        #[arg(long)]
        force: bool,
    },
    /// Run only the job loop (OWNHEALTH_QUEUES). Needs OWNHEALTH_DATABASE_URL.
    Worker,
    /// Exit 0 when /readyz answers on 127.0.0.1:OWNHEALTH_PORT (database, migrations, blob folder and
    /// keyring folder ready); print why when it does not.
    Healthcheck,
    /// Write a consistent backup directory (database dump, blobs, manifest) for restic, readable by
    /// its owner only. Needs OWNHEALTH_DATABASE_URL and pg_dump 17.
    Backup {
        /// The directory to write: new, or empty.
        path: PathBuf,
    },
    /// Load a backup directory into this empty instance and check every state_hash. Needs
    /// OWNHEALTH_DATABASE_URL and pg_restore 17.
    Restore {
        /// A directory `ownhealth backup` wrote.
        path: PathBuf,
        /// Go on when keyring.json is missing or lacks a key of the backup (a copy older than the
        /// backup, or none left after a dead disk): load every record, and the files only of the
        /// profiles whose key the keyring holds. The report lists the others under `keys.missing`.
        #[arg(long)]
        allow_missing_keys: bool,
        /// Go on when files of the backup are missing or damaged: load every record and the files that
        /// are left. The report lists the others under `blobs.left_out`. The restore is then incomplete.
        #[arg(long)]
        allow_missing_files: bool,
    },
    /// Restore a backup into a scratch database, compare with its manifest, drop it. Needs
    /// OWNHEALTH_DATABASE_URL and pg_restore 17.
    VerifyRestore {
        /// A directory `ownhealth backup` wrote.
        path: PathBuf,
    },
    /// Compare every current genome with a ClinVar release (the GRCh38 VCF, bgzipped or plain, from a
    /// local path), write the events and alerts, and print what each dataset got. Exits 1 when a
    /// dataset could not be read. Needs OWNHEALTH_DATABASE_URL.
    ClinvarDiff {
        /// The ClinVar VCF, for example clinvar_20261005.vcf.gz.
        path: PathBuf,
    },
    /// Link an Open Wearables user to a profile. Vincula un usuario de Open Wearables a un perfil.
    OpenwearablesConnect {
        /// The profile's id or short name (alex). El id o el nombre corto del perfil (alex).
        #[arg(long)]
        profile: String,
        /// The Open Wearables user id. El id del usuario de Open Wearables.
        #[arg(long)]
        user: String,
        #[arg(long)]
        admin_email: String,
        /// JSON file with admin_password and api_key. Archivo JSON con admin_password y api_key.
        #[arg(long, default_value = "/dev/stdin")]
        credentials_file: PathBuf,
    },
    /// Delete an Open Wearables user with an API key that works now: a cleanup the sidecar refused,
    /// or a link left stale by a new sidecar (after a restore). Borra un usuario de Open Wearables con
    /// una clave de API que funcione: una limpieza rechazada o un vínculo obsoleto tras restaurar.
    OpenwearablesDelete {
        /// The Open Wearables user id. El id del usuario de Open Wearables.
        #[arg(long)]
        user: String,
        /// JSON file with api_key. Archivo JSON con api_key.
        #[arg(long, default_value = "/dev/stdin")]
        credentials_file: PathBuf,
    },
    /// Encrypt what an install stored before profile keys: each older file under the key of every
    /// profile or pending item that reads it, and each older refresh token under its profile's key.
    /// The job removes a plain copy only when no ownerless reader still needs it. The JSON report
    /// lists the files kept plain. The job runs on demand and can run while the app is up.
    /// You can stop the job at any time and run it again to resume. It exits 1 when something
    /// could not be sealed. Needs OWNHEALTH_DATABASE_URL and the
    /// OWNHEALTH_SECRETS_KEY the install was made with.
    SealLegacy {
        /// Report what a run would do and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Turn wearable_sample into monthly partitions once it holds more than OWNHEALTH_PARTITION_ROWS
    /// rows (default 50000000), with no row copied; once it is partitioned, make next month's
    /// partition ahead of time. Run it as the database owner (the admin service), while the app runs
    /// if you like. You can stop it at any time and run it again to resume. It prints a JSON report and
    /// exits 1 when work is left for a later run. Needs OWNHEALTH_DATABASE_URL.
    Partition {
        /// Instead of a run: delete the samples that inboxes pushed with no file (Health Auto Export,
        /// Nightscout) dated on or after the start of this day in UTC, from the table and from the
        /// samples set aside, and rebuild the rollups of those inboxes from the samples that stay.
        /// Give the date a `needs_maintenance` note names, after setting the device clock right. It
        /// refuses a date that is not ahead of now, and prints what it removed.
        #[arg(long, value_name = "YYYY-MM-DD")]
        drop_pushed_from: Option<ownhealth_ops::partition::NaiveDate>,
    },
    /// Tell whether the job queue is draining: counts and ages per job kind, and one state each (idle,
    /// working, waiting, retrying, delayed, failed, stalled). It names job kinds only, never a person, a
    /// file or an error, and changes nothing. Exits 1 when a kind is failed or stalled; deploy/README.md
    /// says what each state means and what to do. Needs OWNHEALTH_DATABASE_URL.
    QueueHealth {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
}

/// `host:port` of a database URL, for an error a person can act on (never the password).
fn db_target(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    if host.is_empty() {
        "localhost:5432".into()
    } else if host.contains(':') && !host.ends_with(']') {
        host.into()
    } else {
        format!("{host}:5432")
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    // Logs go to stderr, as Python's logging did: stdout carries the reports `verify-restore` and
    // `restore` print, which deploy/restic/restore-test.sh and cron logs read as JSON.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        // colour only on a terminal: container logs and cron mail get plain text
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();
    let cli = Cli::parse();
    match run(cli.cmd).await {
        Ok(code) => code,
        Err(e) => {
            let text = format!("{e:#}");
            if text.contains("pool timed out") || text.contains("Connection refused") {
                // the same source the command used: the variable, its _FILE, or the built-in default
                let url = Settings::from_env().map(|s| s.database_url).unwrap_or_default();
                eprintln!(
                    "error: could not reach the database at {} (set OWNHEALTH_DATABASE_URL, see compose.yaml): {text}",
                    db_target(&url)
                );
            } else {
                eprintln!("error: {text}");
            }
            ExitCode::FAILURE
        }
    }
}

fn report(r: &serde_json::Value) -> anyhow::Result<ExitCode> {
    println!("{}", serde_json::to_string_pretty(r)?);
    Ok(if r["ok"] == serde_json::Value::Bool(true) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The end of a restore that left files out: one line for each file, then the plain sentence. It names a
/// file by its key and its document ids alone, because it ends up in logs. On stderr, because stdout
/// carries only the report.
fn incomplete(r: &serde_json::Value) -> Option<String> {
    let files = r["blobs"]["left_out"].as_array().filter(|files| !files.is_empty())?;
    let missing = files.iter().filter(|f| f["fault"] == "missing").count();
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let mut lines = String::new();
    for f in files {
        let ids: Vec<String> = f["documents"].as_array().into_iter().flatten().map(text).collect();
        let documents = match ids.is_empty() {
            true => String::new(),
            false => format!(", document {}", ids.join(", ")),
        };
        lines += &format!(
            "left out, {}: blob {}{documents}\n",
            text(&f["fault"]),
            text(&f["blob"])
        );
    }
    Some(format!(
        "{lines}This restore is incomplete, because you chose --allow-missing-files. Missing files: {missing}. Damaged \
         files: {}. None of them was put in place. The lines above name them, and so does blobs.left_out in the report.",
        files.len() - missing
    ))
}

async fn run(cmd: Cmd) -> anyhow::Result<ExitCode> {
    ownhealth::register_lanes();
    let settings = Settings::from_env()?;
    // Every command, not only those that build a Runtime: backup and verify-restore compute state
    // hashes, and the minor rule in them must match the server's.
    ownhealth_core::access::set_env_majority(settings.age_of_majority);
    // Every profile's files are sealed under a key made from OWNHEALTH_SECRETS_KEY, so nothing that
    // reads or writes them starts without it. migrate, healthcheck, partition and queue-health never
    // open a blob.
    if !matches!(
        cmd,
        Cmd::Migrate | Cmd::Healthcheck | Cmd::Partition { .. } | Cmd::QueueHealth { .. }
    ) {
        // a restore needs the key the backup was made with: a new one never opens it
        if settings.secrets_key.is_none() && matches!(cmd, Cmd::Restore { .. } | Cmd::VerifyRestore { .. }) {
            anyhow::bail!(ownhealth_core::keys::MISSING_BACKUP_KEY);
        }
        settings.require_secrets_key()?;
    }
    match cmd {
        Cmd::Serve => {
            app::serve(settings).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Backup { path } => {
            println!("{}", ownhealth_ops::backup(&settings, &path).await?.display());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Restore {
            path,
            allow_missing_keys,
            allow_missing_files,
        } => {
            let options = ownhealth_ops::RestoreOptions {
                allow_missing_keys,
                allow_missing_files,
            };
            let result = ownhealth_ops::restore_with_options(&settings, &path, options).await?;
            let code = report(&result)?;
            if let Some(text) = incomplete(&result) {
                eprintln!("{text}");
            }
            Ok(code)
        }
        Cmd::VerifyRestore { path } => report(&ownhealth_ops::verify_restore(&settings, &path).await?),
        Cmd::Healthcheck => Ok(match healthcheck(settings.port).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(why) => {
                eprintln!("unhealthy: http://127.0.0.1:{}/readyz {why}", settings.port);
                ExitCode::FAILURE
            }
        }),
        Cmd::Migrate => {
            let rt = Runtime::new(settings)?;
            let applied = migrate::migrate_embedded(&rt.pool).await?;
            if applied.is_empty() {
                println!("applied: nothing");
            } else {
                println!("applied: {applied:?}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::DemoSeed { force } => {
            let rt = Runtime::new(settings)?;
            migrate::migrate_embedded(&rt.pool).await?;
            app::check_profile_keys(&rt).await?;
            if demo::seed_demo(&rt.pool, &rt.settings, &rt.blobs, force).await? {
                println!("demo household seeded");
            } else {
                println!("demo household exists; use --force to add another");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::ClinvarDiff { path } => {
            let rt = Runtime::new(settings)?;
            app::check_profile_keys(&rt).await?;
            app::recheck_genome_flags(&rt).await?;
            let r = ownhealth_genome::clinvar::diff_release(&rt.pool, &rt.blobs, &path).await?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            // A dataset that could not be read is reported and the others still run; the exit code
            // says so, for a cron or an operator.
            Ok(if r.datasets.iter().any(|d| d.error.is_some()) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Cmd::OpenwearablesConnect {
            profile,
            user,
            admin_email,
            credentials_file,
        } => {
            use ownhealth_core::secrets::SecretString;
            let rt = Runtime::new(settings)?;
            app::check_profile_keys(&rt).await?;
            let contents = tokio::fs::read(credentials_file).await?;
            let credentials: serde_json::Value = serde_json::from_slice(&contents).unwrap_or_default();
            let (password, key) = credentials["admin_password"]
                .as_str()
                .zip(credentials["api_key"].as_str())
                .ok_or_else(|| anyhow::anyhow!("Invalid credentials file. / Archivo de credenciales no válido."))?;
            let profile = ownhealth_devices::openwearables::profile_id(&rt.pool, &profile).await?;
            let user = user.parse().map_err(|_| {
                anyhow::anyhow!(
                    "--user takes the Open Wearables user id. / --user necesita el id del usuario de Open Wearables."
                )
            })?;
            let source = ownhealth_devices::openwearables::connect(
                &rt.job_context(),
                profile,
                user,
                &admin_email,
                &SecretString::new(password),
                &SecretString::new(key),
            )
            .await?;
            println!(
                "Linked: Open Wearables user {user} syncs into profile {profile} (source {source}). Providers outside the allowlist are off, and the first pull is queued."
            );
            println!(
                "Vinculado: el usuario {user} de Open Wearables se sincroniza con el perfil {profile} (fuente {source}). Los proveedores fuera de la lista permitida están desactivados y la primera sincronización está en cola."
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::OpenwearablesDelete { user, credentials_file } => {
            use ownhealth_core::secrets::SecretString;
            let rt = Runtime::new(settings)?;
            app::check_profile_keys(&rt).await?;
            let contents = tokio::fs::read(credentials_file).await?;
            let credentials: serde_json::Value = serde_json::from_slice(&contents).unwrap_or_default();
            let key = credentials["api_key"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Invalid credentials file. / Archivo de credenciales no válido."))?;
            let user = user.parse().map_err(|_| {
                anyhow::anyhow!(
                    "--user takes the Open Wearables user id. / --user necesita el id del usuario de Open Wearables."
                )
            })?;
            ownhealth_devices::openwearables::delete(&rt.job_context(), user, &SecretString::new(key)).await?;
            println!(
                "Deleted: Open Wearables user {user} and its link in OwnHealth. The readings already stored stay."
            );
            println!(
                "Borrado: el usuario {user} de Open Wearables y su vínculo en OwnHealth. Las lecturas ya guardadas se quedan."
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::SealLegacy { dry_run } => {
            let rt = Runtime::new(settings)?;
            let mut conn = rt.pool.acquire().await?;
            if !migrate::pending(&mut conn, &migrate::embedded()?).await?.is_empty() {
                anyhow::bail!("the database is not migrated: run `ownhealth migrate` first");
            }
            drop(conn);
            app::check_profile_keys(&rt).await?;
            let sb = ownhealth_core::secrets::SecretBox::from_settings(&rt.settings)?.with_keys(rt.blobs.keyring());
            report(&ownhealth_ops::seal_legacy(&rt.pool, &rt.blobs, &sb, dry_run).await?)
        }
        Cmd::Partition { drop_pushed_from } => {
            let rt = Runtime::new(settings)?;
            let mut conn = rt.pool.acquire().await?;
            if !migrate::pending(&mut conn, &migrate::embedded()?).await?.is_empty() {
                anyhow::bail!("the database is not migrated: run `ownhealth migrate` first");
            }
            drop(conn);
            let opts = ownhealth_ops::partition::Options::new(rt.settings.partition_rows);
            match drop_pushed_from {
                Some(from) => report(&ownhealth_ops::partition::drop_pushed(&rt.pool, &opts, from).await?),
                None => report(&ownhealth_ops::partition::run(&rt.pool, &opts).await?),
            }
        }
        Cmd::QueueHealth { json } => {
            // the pool alone: the check has to work when the data folder does not
            let pool = Runtime::lazy_pool(&settings)?;
            migrate::check_schema_known(&pool).await?;
            let mut conn = pool.acquire().await?;
            if !migrate::pending(&mut conn, &migrate::embedded()?).await?.is_empty() {
                anyhow::bail!("the database is not migrated: run `ownhealth migrate` first");
            }
            let health = queue_health::check(&mut conn).await?;
            if json {
                return report(&health.json());
            }
            print!("{}", health.text());
            Ok(if health.ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Cmd::Worker => {
            let rt = Runtime::new(settings)?;
            migrate::check_schema_known(&rt.pool).await?;
            app::check_profile_keys(&rt).await?;
            app::recheck_genome_flags(&rt).await?;
            app::sweep_spools(&rt);
            app::sweep_unkeyed(&rt).await;
            app::requeue_dead_removals(&rt).await;
            // OCR turned on after scans arrived (or a 0.2.0 database): queue the scans that wait
            if rt.settings.ocr && rt.settings.queues.iter().any(|q| q == "ocr") {
                match ownhealth_ocr::job::backfill(&rt.pool).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(documents = n, "queued waiting scans for OCR"),
                    Err(e) => tracing::warn!(error = %e, "could not queue waiting scans for OCR"),
                }
            }
            let (stop, rx) = tokio::sync::watch::channel(false);
            let mut workers = jobs::start_workers(&rt.job_context(), rx.clone());
            // Genome datasets imported before their record extents were stored (#467): in the background.
            workers.push(app::genome_extents_backfill(&rt, rx.clone()));
            workers.push(app::spool_sweeper(&rt, rx));
            app::shutdown_signal().await;
            let _ = stop.send(true);
            for w in workers {
                let _ = w.await;
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// A plain HTTP/1.0 GET of /readyz on loopback, 3 s budget, like Python's urlopen check. The error
/// is the status line the server answered and the reason it gave, or why there was none.
async fn healthcheck(port: u16) -> Result<(), String> {
    let probe = async {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        s.write_all(b"GET /readyz HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").await?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await?;
        Ok::<Vec<u8>, std::io::Error>(buf)
    };
    match tokio::time::timeout(std::time::Duration::from_secs(3), probe).await {
        Err(_) => Err("no answer in 3 s".into()),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(buf)) if buf.starts_with(b"HTTP/1.0 200") || buf.starts_with(b"HTTP/1.1 200") => Ok(()),
        Ok(Ok(buf)) => {
            let text = String::from_utf8_lossy(&buf);
            let status = text.lines().next().unwrap_or("an empty answer").to_string();
            // the reason /readyz gives (a keyring folder to fix), so `docker inspect` shows the fix
            let why = text
                .split_once("\r\n\r\n")
                .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok())
                .and_then(|v| v["detail"]["message"].as_str().map(str::to_string));
            Err(match why {
                Some(why) => format!("{status}: {why}"),
                None => status,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::db_target;

    #[test]
    fn seal_legacy_help_explains_why_plain_files_stay() {
        use clap::CommandFactory;
        let mut cli = super::Cli::command();
        let help = cli
            .find_subcommand_mut("seal-legacy")
            .expect("seal-legacy is a CLI subcommand")
            .render_long_help()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains("only when no ownerless reader still needs it"), "{help}");
        assert!(help.contains("report lists the files kept plain"), "{help}");
    }

    #[test]
    fn database_target_names_host_and_port_never_the_password() {
        assert_eq!(
            db_target("postgresql://oh:s3cret@db:5433/oh?sslmode=require"),
            "db:5433"
        );
        assert_eq!(db_target("postgresql+psycopg://oh@db/oh"), "db:5432");
        assert_eq!(db_target("postgresql://127.0.0.1:55432/x"), "127.0.0.1:55432");
    }
}
