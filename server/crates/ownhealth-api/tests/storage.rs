//! A disk that fills up while a file is stored: an upload gets a clear answer and leaves nothing behind,
//! an import waits, and both work once there is space.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app, glucose_pdf};
use ownhealth_core::blobs::{BlobOwner, BlobStore, HOLD_JOB, REMOVE_UPLOAD_JOB, Step};
use ownhealth_core::jobs::{JobContext, run_one};
use ownhealth_core::storage::{Space, Spaces};
use serde_json::{Value, json};

/// "No space left on device" as Linux and macOS number it (ENOSPC).
const NO_SPACE: i32 = 28;

/// `store` with its temporary files and its documents on two disks, each with space.
fn two_disks(store: &BlobStore) -> BlobStore {
    let free = |volume| Space { volume, free: 1 << 40 };
    store.clone().with_spaces(move || Spaces {
        temporary: free(1),
        documents: free(2),
    })
}

/// The kernel refuses a write of an upload: staging it fills the disk of the temporary files, publishing
/// it the documents' one.
#[tokio::test]
async fn an_upload_names_the_disk_that_refused_its_write() -> R {
    let mut a = app().await?;
    let store = a.rt.blobs.clone();
    let pdf = glucose_pdf("LN-NO-SPACE");
    for (step, disk) in [(Step::Stage, "temporary files"), (Step::Land, "document storage")] {
        a.rt.blobs = two_disks(&store).failing(step, NO_SPACE);
        let (s, v) = a
            .upload("alex", &[("profile", "alex")], &[("labnorte.pdf", &pdf)])
            .await?;
        assert_eq!(s, StatusCode::INSUFFICIENT_STORAGE, "{step:?}: {v}");
        assert_eq!(v["detail"]["code"], "storage_full", "{step:?}: {v}");
        let message = v["detail"]["message"].as_str().unwrap_or_default();
        let start = format!("not enough free space for {disk}. Nothing was changed.");
        assert!(message.starts_with(&start), "{step:?}: {message}");
        assert_eq!(a.count("select count(*) from document").await?, 0, "{step:?}");
    }
    a.rt.blobs = store;
    let (s, v) = a
        .upload("alex", &[("profile", "alex")], &[("labnorte.pdf", &pdf)])
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    Ok(())
}

/// A synthetic Dexcom Clarity export with one reading.
const CLARITY: &[u8] = b"Index,Timestamp (YYYY-MM-DDThh:mm:ss),Event Type,Event Subtype,Patient Info,Device Info,\
Source Device ID,Glucose Value (mg/dL),Insulin Value (u),Carb Value (grams),Duration (hh:mm:ss),\
Glucose Rate of Change (mg/dL/min),Transmitter Time (Long Integer),Transmitter ID\n\
1,2026-11-14T20:00:17,EGV,,,,iOS G7,120,,,,,3456000,7Q2RLX\n";

/// Runs the next import of `kind` with `blobs`. Its job after that: state, attempts and error.
async fn run(a: &App, kind: &str, blobs: BlobStore) -> anyhow::Result<(String, i32, String)> {
    let ctx = JobContext {
        blobs,
        ..a.rt.job_context()
    };
    sqlx::query("update job set run_after = now() where kind = $1 and state = 'queued'")
        .bind(kind)
        .execute(&a.rt.pool)
        .await?;
    let ran = run_one(&ctx, "core", Some(&[kind.to_string()])).await?;
    anyhow::ensure!(ran.is_some(), "no {kind} was ready");
    Ok(
        sqlx::query_as("select state, attempts, coalesce(last_error, '') from job where kind = $1")
            .bind(kind)
            .fetch_one(&a.rt.pool)
            .await?,
    )
}

/// The one job of `kind` as `who` reads it.
async fn shown(a: &App, who: &str, kind: &str) -> anyhow::Result<Value> {
    let (s, v) = a.get(who, "/jobs").await?;
    anyhow::ensure!(s == StatusCode::OK, "{v}");
    let job = v["jobs"].as_array().into_iter().flatten().find(|j| j["kind"] == kind);
    job.cloned().ok_or_else(|| anyhow::anyhow!("{who} sees no {kind}: {v}"))
}

/// The imports that say nothing about disks themselves wait too: one whose error names no disk, and one
/// whose word layers do not fit. Who may see the file reads why it waits. To who may not, the waiting job
/// is the job of the upload that has not started.
#[tokio::test]
async fn an_import_without_a_disk_check_waits_and_then_finishes() -> R {
    ownhealth_devices::register();
    ownhealth_ingest_pdf::register();
    let pdf = glucose_pdf("LN-WORDS");
    for (kind, name, bytes, step, disk) in [
        ("import.cgm_csv", "clarity.csv", CLARITY, Step::Read, "server storage"),
        ("import.pdf", "labnorte.pdf", &pdf[..], Step::Land, "document storage"),
    ] {
        let a = app().await?;
        let fields = [("profile", "alex"), ("timezone", "Europe/Madrid")];
        let (s, v) = a.upload("alex", &fields, &[(name, bytes)]).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        let hidden = kind == "import.cgm_csv";
        if hidden {
            sqlx::query(
                "update profile_grant set categories = array_remove(categories, 'read:wearables') where profile_id = $1 \
                 and user_id = (select user_id from profile where id = $2)",
            )
            .bind(a.family.profile("alex"))
            .bind(a.family.profile("sam"))
            .execute(&a.rt.pool)
            .await?;
        }
        let before = shown(&a, "sam", kind).await?;
        assert_eq!(before["state"], "queued", "{before}");
        let store = two_disks(&a.rt.blobs);
        for _ in 0..2 {
            let (state, attempts, error) = run(&a, kind, store.clone().failing(step, NO_SPACE)).await?;
            assert_eq!((state.as_str(), attempts), ("queued", 0), "{kind}: {error}");
            let start = format!("StorageFullError: not enough free space for {disk}. ");
            assert!(error.starts_with(&start), "{kind}: {error}");
            assert_eq!(shown(&a, "alex", kind).await?["last_error"], json!(error), "{kind}");
            if hidden {
                assert_eq!(shown(&a, "sam", kind).await?, before, "{kind}");
            }
        }
        let (state, attempts, error) = run(&a, kind, store).await?;
        assert_eq!((state.as_str(), attempts), ("done", 1), "{kind}: {error}");
        assert_eq!(a.count("select count(*) from document").await?, 1, "{kind}");
    }
    Ok(())
}

/// The database runs full after an export's recordings went into the document storage. Their rows are
/// gone, so nobody holds the files: they go with the next clean-up, whether the import waits or its wait
/// is over, and one that something else holds stays. The next run stores them again, once.
#[tokio::test]
async fn recordings_stored_before_a_failure_do_not_stay_behind() -> R {
    use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
    ownhealth_ingest_structured::register();
    ownhealth_auth::household::register();
    let kind = "import.apple_health";
    let mut export = std::io::Cursor::new(Vec::new());
    write_export_to(
        &mut export,
        &ExportSpec {
            days: 2,
            ecg_count: 2,
            ..ExportSpec::default()
        },
    )?;
    let export = export.into_inner();
    for over in [true, false] {
        let a = app().await?;
        let owner = BlobOwner::Profile(a.family.profile("alex"));
        let (s, v) = a
            .upload("alex", &[("profile", "alex")], &[("export.zip", &export)])
            .await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        let zip = v["items"][0]["sha256"].as_str().unwrap_or_default().to_string();
        sqlx::raw_sql(
            "create function no_space() returns trigger language plpgsql as $$ begin \
             raise exception 'x' using errcode = 'disk_full'; end $$; \
             create trigger no_space before update on document for each row \
             when (new.flags ? 'apple_health') execute function no_space()",
        )
        .execute(&a.rt.pool)
        .await?;
        if over {
            sqlx::query("update job set created_at = now() - interval '31 days' where kind = $1")
                .bind(kind)
                .execute(&a.rt.pool)
                .await?;
        }
        let (state, attempts, error) = run(&a, kind, a.rt.blobs.clone()).await?;
        let expected = if over { ("dead", 1) } else { ("queued", 0) };
        assert_eq!((state.as_str(), attempts), expected, "{error}");
        assert!(error.contains("space for the database"), "{error}");
        assert_eq!(a.count("select count(*) from document").await?, 0);
        let recordings: Vec<String> = sqlx::query_scalar(
            "select payload->>'blob_sha256' from job where kind = $1 and state = 'queued' and run_after <= now() \
             order by id",
        )
        .bind(HOLD_JOB)
        .fetch_all(&a.rt.pool)
        .await?;
        assert_eq!(recordings.len(), 2, "the clean-up of the recordings is not due");
        for sha in &recordings {
            assert!(a.rt.blobs.exists(owner, sha), "the failure came before the recordings");
        }
        // one of the two files came another way as well
        let mut c = a.conn().await?;
        let source: uuid::Uuid = sqlx::query_scalar(
            "insert into source (household_id, profile_id, kind, label) \
             values ($1, $2, 'health_auto_export', 'Inbox') returning id",
        )
        .bind(a.family.household_id)
        .bind(a.family.profile("alex"))
        .fetch_one(&mut *c)
        .await?;
        sqlx::query(
            "insert into source_item (source_id, external_id, blob_sha256) values ($1, 'x', decode($2, 'hex'))",
        )
        .bind(source)
        .bind(&recordings[0])
        .execute(&mut *c)
        .await?;
        drop(c);
        let kinds = [HOLD_JOB.to_string(), REMOVE_UPLOAD_JOB.to_string()];
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 10, Some(&kinds)).await?;
        let there = |sha: &str| a.rt.blobs.exists(owner, sha);
        assert_eq!(
            (there(&recordings[0]), there(&recordings[1]), there(&zip)),
            (true, false, !over),
            "the wait is over: {over}"
        );
        if over {
            continue;
        }
        sqlx::query("drop trigger no_space on document")
            .execute(&a.rt.pool)
            .await?;
        let (state, attempts, error) = run(&a, kind, a.rt.blobs.clone()).await?;
        assert_eq!((state.as_str(), attempts), ("done", 1), "{error}");
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 10, Some(&kinds)).await?;
        for sha in &recordings {
            assert!(a.rt.blobs.exists(owner, sha), "a recording of the finished import went");
        }
        assert_eq!(
            a.count("select count(*) from document where doc_type = 'ecg'").await?,
            2
        );
        assert_eq!(a.count("select count(*) from document").await?, 3);
    }
    Ok(())
}

/// An upload larger than the free space of a real small disk: the answer names the disk by what it
/// holds, nothing of the upload stays, and a file that fits goes in right after.
#[tokio::test]
#[ignore = "needs a small disk of its own: scripts/small-disk.sh"]
async fn an_upload_that_fills_the_disk_says_so_and_leaves_nothing() -> R {
    let small = std::env::var("OWNHEALTH_SMALL_DISK").expect("run it through scripts/small-disk.sh");
    let mut a = app().await?;
    a.dir = tempfile::tempdir_in(small)?;
    let mut settings = a.db.settings(a.dir.path())?;
    settings.dev_auth = false;
    a.rt = ownhealth_core::Runtime::with_pool(settings, a.db.pool.clone())?;
    let free = a.rt.blobs.spaces()?.temporary.free;
    assert!(free < 64 << 20, "not a small disk: {free} bytes free");

    let pdf = glucose_pdf("LN-SMALL-DISK");
    // a PDF by its first bytes: one that does not fit at all, and one whose sealed copy does not
    for size in [free + (1 << 20), free / 4 * 3] {
        let mut big = pdf.clone();
        big.resize(usize::try_from(size)?, b' ');
        let (s, v) = a.upload("alex", &[("profile", "alex")], &[("big.pdf", &big)]).await?;
        assert_eq!(s, StatusCode::INSUFFICIENT_STORAGE, "{v}");
        assert_eq!(v["detail"]["code"], "storage_full");
        assert_eq!(
            v["detail"]["message"],
            "not enough free space for document storage. Nothing was changed. \
             The same request works again once there is space"
        );
        let left: Vec<_> = std::fs::read_dir(a.rt.settings.blobs_path().join("tmp"))?.collect();
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(a.count("select count(*) from document").await?, 0);
        assert_eq!(a.count("select count(*) from job").await?, 0);
    }
    let (s, v) = a
        .upload("alex", &[("profile", "alex")], &[("labnorte.pdf", &pdf)])
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(a.count("select count(*) from document").await?, 1);
    Ok(())
}
