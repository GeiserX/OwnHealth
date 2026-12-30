//! Synthetic Garmin account exports through the upload dispatcher and worker.
//! Member layout follows https://knownpace.com/articles/garmin-account-export-what-is-inside/.
//! The Garmin Local Archive inventory documents the healthStatusData and userBioMetrics fields:
//! https://github.com/Wewoc/Garmin_Local_Archive/blob/5f65d71e28ff89299f8febef2169cf94808b3303/src/docs/REFERENCE_GARMIN_EXPORT.md
//! The daily resting pulse field is documented in the supplementary data extraction code at
//! https://www.jstage.jst.go.jp/article/indhealth/63/4/63_2024-0186/_article.
mod common;

use std::io::{Cursor, Write};

use common::{Env, R};
use ownhealth_core::arrive::{Arrival, Arrived, arrive};
use ownhealth_core::blobs::{BlobOwner, REMOVE_UPLOAD_JOB};
use ownhealth_core::documents::{StoredFile, dispatch_upload, sniff};
use ownhealth_core::jobs;
use serde_json::{Value, json};
use sqlx::Acquire;
use uuid::Uuid;
use zip::write::SimpleFileOptions;

const RUN: &[u8] = include_bytes!("../../../../fixtures/fit/lucia-run-gps.fit");

fn zip(members: &[(&str, &[u8])]) -> anyhow::Result<Vec<u8>> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in members {
        if name.ends_with('/') {
            writer.add_directory(*name, SimpleFileOptions::default())?;
        } else if let Some(target) = bytes.strip_prefix(b"symlink:") {
            writer.add_symlink(*name, std::str::from_utf8(target)?, SimpleFileOptions::default())?;
        } else {
            writer.start_file(*name, SimpleFileOptions::default())?;
            writer.write_all(bytes)?;
        }
    }
    Ok(writer.finish()?.into_inner())
}

fn history(root: &str) -> anyhow::Result<Vec<u8>> {
    let deeper = zip(&[("held.txt", b"never read")])?;
    let fit_zip = zip(&[
        ("rides/morning.fit", RUN),
        ("rides/lucia.rivera@example.org_7.fit", b"not FIT"),
        ("rides/note.txt", b"not a workout"),
        ("rides/extra.zip", &deeper),
        ("../escape.fit", RUN),
    ])?;
    let members: &[(&str, &[u8])] = &[
        ("DI-Connect-Empty/", b""),
        ("DI-Connect-Aggregator/UDSFile_20240101_20240401.json",
         br#"[{"calendarDate":"2024-01-04","totalSteps":6200,"currentDayRestingHeartRate":56,"restingHeartRate":61,"activeKilocalories":210,"wellnessStartTimeGmt":"2024-01-03T23:00:00.0","wellnessStartTimeLocal":"2024-01-04T00:00:00.0"}]"#),
        ("DI-Connect-Wellness/2024-01-01_2024-04-01_123_sleepData.json",
         br#"[{"calendarDate":"2024-01-04","sleepStartTimestampGMT":"2024-01-03T22:00:00Z","sleepEndTimestampGMT":"2024-01-04T06:00:00Z","deepSleepSeconds":3600,"lightSleepSeconds":18000,"remSleepSeconds":5400}]"#),
        ("DI-Connect-Wellness/123_userBioMetrics.json", br#"[{"metaData":{"calendarDate":"2024-01-04"},"weight":{"weight":61200,"timestampGMT":"2024-01-04T08:00:00.0"}},{"metaData":{"calendarDate":"2024-01-05"},"weight":{"weight":70000,"sourceType":"USER_SETTING"}}]"#),
        ("DI-Connect-Aggregator/BloodPressureFile_20240101_20240401.json",
         br#"[{"measurementTimestampGMT":"2024-01-04T08:30:00Z","systolic":118,"diastolic":75}]"#),
        ("DI-Connect-Wellness/123_healthStatusData.json",
         br#"[{"calendarDate":"2024-01-04","metrics":[{"type":"HR","value":52},{"type":"HRV","value":42,"baselineLowerLimit":38}]}]"#),
        ("DI-Connect-Uploaded-Files/UploadedFiles_0-_Part1.zip", &fit_zip),
        ("DI-Connect-Wellness/123_userSettings.json", br#"{"private":"GPS and account marker"}"#),
        ("DI-Connect-Wellness/124_sleepData.json", b"broken JSON"),
        ("DI-Connect-Aggregator/UDSFile_empty.json", br#"[{"retro":false}]"#),
        ("DI-Connect-Fitness/lucia.rivera@example.org_0_summarizedActivities.json", b"[]"),
        ("DI-Connect-Wellness/link_sleepData.json", b"symlink:123_sleepData.json"),
    ];
    let names: Vec<_> = members
        .iter()
        .map(|(name, bytes)| (format!("{root}{name}"), *bytes))
        .collect();
    let paths: Vec<_> = names.iter().map(|(name, bytes)| (name.as_str(), *bytes)).collect();
    zip(&paths)
}

async fn upload(env: &Env, archive: &[u8]) -> anyhow::Result<(i64, String)> {
    let profile = env.fam.profile("lucia");
    let sha = env.blobs.put_bytes(BlobOwner::Profile(profile), archive)?;
    let mut conn = env.db.pool.acquire().await?;
    let answer = dispatch_upload(
        &mut conn,
        &env.blobs,
        env.fam.household_id,
        profile,
        &[StoredFile {
            filename: "garmin.zip".into(),
            sha256: sha.clone(),
            size: archive.len() as i64,
        }],
        None,
    )
    .await?;
    assert_eq!(answer["items"][0]["kind"], "garmin_zip");
    Ok((answer["items"][0]["job_id"].as_i64().expect("Garmin import job"), sha))
}

async fn result(env: &Env, id: i64) -> anyhow::Result<Value> {
    jobs::drain(&env.ctx, "core", 5, None).await?;
    let (state, result, error): (String, Option<Value>, Option<String>) =
        sqlx::query_as("select state, result, last_error from job where id = $1")
            .bind(id)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(state, "done", "{error:?}");
    Ok(result.expect("Garmin job result"))
}

#[tokio::test]
async fn uploads_garmin_history_and_accounts_for_every_file() -> R {
    for root in ["DI_CONNECT/", "Account Export/DI_CONNECT/", ""] {
        let env = Env::new().await?;
        let archive = history(root)?;
        let (id, raw_sha) = upload(&env, &archive).await?;
        let out = result(&env, id).await?;
        let doc: uuid::Uuid = out["document_id"].as_str().expect("document id").parse()?;
        let profile = env.fam.profile("lucia");
        assert_eq!(out["accepted"], 41, "{out}");
        let details = &out["garmin"];
        // a finished day's step total covers its whole day, not one hour of 24
        let day_coverage: Option<f32> = sqlx::query_scalar(
            "select coverage from wearable_rollup where profile_id = $1 and metric = 'steps' and bucket = 'day' \
             and t = '2024-01-04T00:00:00Z'",
        )
        .bind(profile)
        .fetch_optional(&env.db.pool)
        .await?;
        assert_eq!(day_coverage, Some(1.0));
        // five JSON files and one FIT file: the UploadedFiles part that holds it is no file of its own
        assert_eq!(details["files_imported"], 6);
        assert_eq!(details["gps_left_out"], true);
        let omitted = details["not_imported"].as_array().expect("omitted files");
        // a folder is no file, so it is not listed
        assert_eq!(omitted.len(), 9, "{omitted:?}");
        for (name, reason) in [
            ("userSettings.json", "unsupported"),
            ("124_sleepData.json", "invalid_json"),
            ("UDSFile_empty.json", "no_readings"),
            ("UploadedFiles_0-_Part1.zip / rides/<email>_7.fit", "invalid_fit"),
            ("note.txt", "unsupported"),
            ("extra.zip", "nesting_limit"),
            ("escape.fit", "unsafe_path"),
            ("DI-Connect-Fitness/<email>_0_summarizedActivities.json", "unsupported"),
            ("link_sleepData.json", "unsafe_path"),
        ] {
            assert!(
                omitted
                    .iter()
                    .any(|e| e["member"].as_str().is_some_and(|s| s.ends_with(name)) && e["reason"] == reason),
                "{name}: {omitted:?}"
            );
        }
        let points: Vec<(String, f32)> = sqlx::query_as(
            "select metric, v from wearable_sample where profile_id = $1 and document_id = $2 and metric <> 'hr' order by metric, v"
        ).bind(profile).bind(doc).fetch_all(&env.db.pool).await?;
        assert_eq!(
            points,
            [
                ("active_energy".into(), 210.0),
                ("active_energy".into(), 312.0),
                ("bp_diastolic".into(), 75.0),
                ("bp_systolic".into(), 118.0),
                ("distance".into(), 5.23),
                ("hr_resting".into(), 56.0),
                ("hrv_rmssd".into(), 42.0),
                ("sleep_asleep".into(), 450.0),
                ("sleep_in_bed".into(), 480.0),
                ("steps".into(), 6200.0),
                ("weight".into(), 61.2),
            ]
        );
        let stored: (String, String) =
            sqlx::query_as("select doc_type, encode(blob_sha256, 'hex') from document where id = $1")
                .bind(doc)
                .fetch_one(&env.db.pool)
                .await?;
        assert_eq!(stored.0, "wearables");
        let owner = BlobOwner::Profile(profile);
        assert_ne!(stored.1, raw_sha);
        assert!(!env.blobs.exists(owner, &raw_sha));
        let kept = env.blobs.get_bytes(owner, &stored.1)?;
        let lines = std::str::from_utf8(&kept)?.lines();
        let entries: Vec<Value> = lines.map(serde_json::from_str).collect::<Result<_, _>>()?;
        assert_eq!(entries[0]["archive_sha256"], raw_sha);
        assert_eq!(entries.len(), 42);
        assert!(
            entries[0]["members"]
                .as_array()
                .expect("archive member list")
                .iter()
                .any(|m| {
                    m["fit"] == true
                        && m["name"]
                            .as_str()
                            .is_some_and(|name| name.ends_with("UploadedFiles_0-_Part1.zip / rides/morning.fit"))
                })
        );
        for reading in &entries[1..] {
            assert_eq!(reading.as_object().expect("reading object").len(), 6, "{reading}");
            assert!(reading["value"].is_number());
            if reading["metric"] == "steps" {
                assert_eq!(reading["offset_min"], 60);
                assert_eq!(reading["start"], "2024-01-03T23:00:00Z");
            }
        }
        assert!(!std::str::from_utf8(&kept)?.contains("GPS and account marker"));
        // the account's email address is in no stored name: not in the readings, the flags or the result
        let flags: Value = sqlx::query_scalar("select flags from document where id = $1")
            .bind(doc)
            .fetch_one(&env.db.pool)
            .await?;
        for text in [
            std::str::from_utf8(&kept)?.to_string(),
            flags.to_string(),
            out.to_string(),
        ] {
            assert!(!text.contains("example.org"), "{text}");
        }

        let (again, _) = upload(&env, &archive).await?;
        let repeated = result(&env, again).await?;
        assert_eq!(repeated["document_id"], json!(doc));
        assert_eq!(repeated["accepted"], 0);
        assert_eq!(repeated["reasons"]["duplicate"], 41);
    }
    Ok(())
}

/// Each file job of an export in `env` drained; the state, result and error of job `id`.
async fn outcome(env: &Env, id: i64) -> anyhow::Result<(String, Option<Value>, Option<String>)> {
    jobs::drain(&env.ctx, "core", 5, None).await?;
    Ok(
        sqlx::query_as("select state, result, last_error from job where id = $1")
            .bind(id)
            .fetch_one(&env.db.pool)
            .await?,
    )
}

fn uds(days: &[(&str, i64)]) -> Vec<u8> {
    let rows: Vec<String> = days
        .iter()
        .map(|(d, s)| format!(r#"{{"calendarDate":"{d}","totalSteps":{s}}}"#))
        .collect();
    format!("[{}]", rows.join(",")).into_bytes()
}

const UDS: &str = "DI_CONNECT/DI-Connect-Aggregator/UDSFile_1.json";

#[test]
fn an_apple_health_marker_wins_over_a_garmin_member_in_either_order() -> R {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("a.zip");
    for order in [
        [(UDS, b"[]" as &[u8]), ("apple_health_export/export.xml", b"<x/>")],
        [("apple_health_export/export.xml", b"<x/>" as &[u8]), (UDS, b"[]")],
    ] {
        std::fs::write(&path, zip(&order)?)?;
        assert_eq!(sniff("a.zip", b"PK\x03\x04", Some(&path)), "apple_health_zip");
    }
    Ok(())
}

#[tokio::test]
async fn a_garmin_zip_from_an_inbox_keeps_its_channel_and_releases_the_raw_blob() -> R {
    let env = Env::new().await?;
    let profile = env.fam.profile("lucia");
    let inbox = env.source("folder", Some("lucia"), json!({}), None).await?;
    let archive = zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?;
    let owner = BlobOwner::Profile(profile);
    let sha = env.blobs.put_bytes(owner, &archive)?;
    let mut c = env.db.pool.acquire().await?;
    let arrival = Arrival {
        source_id: Some(inbox.id),
        external_id: Some("first-arrival"),
        filename: Some("garmin.zip"),
        ..Arrival::new(env.fam.household_id, profile, "folder", &sha, archive.len() as i64)
    };
    let mut tx = c.begin().await?;
    ownhealth_core::arrive::lock_arrival(&mut tx, profile, Some("garmin")).await?;
    let Arrived::Queued { job_id: Some(id), .. } = arrive(&mut tx, &env.blobs, &arrival).await? else {
        anyhow::bail!("first inbox arrival did not enqueue the import");
    };
    tx.commit().await?;
    let doc: Uuid = result(&env, id).await?["document_id"]
        .as_str()
        .expect("document")
        .parse()?;
    let channels: Vec<(String, String)> = sqlx::query_as(
        "select d.mime, s.channel from document d join document_source s on s.document_id = d.id \
         where d.profile_id = $1 and d.doc_type = 'wearables'",
    )
    .bind(profile)
    .fetch_all(&env.db.pool)
    .await?;
    assert_eq!(channels, [("application/x-ndjson".to_string(), "folder".to_string())]);
    assert!(!env.blobs.exists(owner, &sha), "raw ZIP still exists");
    let ledger_sha: String = sqlx::query_scalar(
        "select encode(blob_sha256, 'hex') from source_item where source_id = $1 and external_id = $2",
    )
    .bind(inbox.id)
    .bind(arrival.external_id)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(ledger_sha, sha);

    env.blobs.put_bytes(owner, &archive)?;
    let duplicate = Arrival {
        external_id: Some("second-arrival"),
        ..arrival
    };
    let mut tx = c.begin().await?;
    ownhealth_core::arrive::lock_arrival(&mut tx, profile, Some("garmin")).await?;
    assert_eq!(
        arrive(&mut tx, &env.blobs, &duplicate).await?,
        Arrived::Duplicate { document_id: doc }
    );
    tx.commit().await?;
    jobs::drain(&env.ctx, "core", 5, None).await?; // the queued removal of the copy runs
    assert!(!env.blobs.exists(owner, &sha), "duplicate stored the raw ZIP again");

    env.blobs.put_bytes(owner, &archive)?;
    let mut tx = c.begin().await?;
    ownhealth_core::arrive::lock_arrival(&mut tx, profile, Some("garmin")).await?;
    assert_eq!(
        arrive(&mut tx, &env.blobs, &duplicate).await?,
        Arrived::AlreadySeen { document_id: Some(doc) },
    );
    tx.commit().await?;
    jobs::drain(&env.ctx, "core", 5, None).await?; // the queued removal of the copy runs
    assert!(
        !env.blobs.exists(owner, &sha),
        "a repeated inbox item stored the ZIP again"
    );
    Ok(())
}

#[tokio::test]
async fn a_run_again_after_its_commit_returns_the_same_answer() -> R {
    let env = Env::new().await?;
    let (id, sha) = upload(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
    let job = jobs::claim(
        &env.ctx.pool,
        "core",
        &env.ctx.worker_id,
        Some(&["import.garmin_zip".into()]),
    )
    .await?
    .expect("Garmin job");
    assert_eq!(job.id, id);
    let handler = jobs::handler_for(&job.kind).expect("Garmin handler");
    let first = handler(env.ctx.clone(), job).await?.expect("Garmin result");
    // the upload's removal job, queued by the import, runs; the Garmin job keeps its lease
    jobs::drain(&env.ctx, "core", 5, Some(&[REMOVE_UPLOAD_JOB.to_string()])).await?;
    assert!(!env.blobs.exists(BlobOwner::Profile(env.fam.profile("lucia")), &sha));

    // The handler committed, but the worker stopped before completing its lease.
    sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1 and state = 'running'")
        .bind(id)
        .execute(&env.db.pool)
        .await?;
    assert_eq!(jobs::reap_expired(&env.ctx.pool).await?, 1);
    // the reaper queues it again after a backoff: run it now
    sqlx::query("update job set run_after = now() where id = $1 and state = 'queued'")
        .bind(id)
        .execute(&env.db.pool)
        .await?;
    assert_eq!(result(&env, id).await?, first);
    Ok(())
}

/// The worker stops on the last attempt, after the commit that saved the readings and before it let go of the
/// ZIP, or it fails there. The job is done, nobody is told that the import failed, and the ZIP goes. An export
/// without readings names no document and is as complete. A result that is only progress still ends dead.
#[tokio::test]
async fn a_last_attempt_that_saved_its_readings_ends_done_and_lets_go_of_the_zip() -> R {
    let (day, empty) = (uds(&[("2024-01-04", 6200)]), uds(&[]));
    for (rows, saved, expired) in [
        (&day, true, true),
        (&day, true, false),
        (&empty, true, true),
        (&day, false, true),
        (&day, false, false),
    ] {
        let case = format!("{} bytes, saved {saved}, expired {expired}", rows.len());
        let env = Env::new().await?;
        let pool = &env.db.pool;
        let (id, sha) = upload(&env, &zip(&[(UDS, rows)])?).await?;
        sqlx::query("update job set max_attempts = 1 where id = $1")
            .bind(id)
            .execute(pool)
            .await?;
        let last = jobs::claim(pool, "core", &env.ctx.worker_id, Some(&["import.garmin_zip".into()]))
            .await?
            .expect("Garmin job");
        assert_eq!((last.id, last.attempts), (id, last.max_attempts), "{case}");
        let answer = if saved {
            let handler = jobs::handler_for(&last.kind).expect("Garmin handler");
            let answer = handler(env.ctx.clone(), last.clone()).await?.expect("Garmin result");
            assert_eq!(answer.get("document_id").is_some(), rows == &day, "{case}: {answer}");
            // as an older version left it at the commit: the ZIP is not let go yet
            sqlx::query("delete from job where kind = $1")
                .bind(REMOVE_UPLOAD_JOB)
                .execute(pool)
                .await?;
            sqlx::query("update job set payload = payload - 'upload_released' where id = $1")
                .bind(id)
                .execute(pool)
                .await?;
            answer
        } else {
            let read = json!({"accepted": 1, "garmin": {"members": 1}});
            sqlx::query("update job set result = $2 where id = $1")
                .bind(id)
                .bind(&read)
                .execute(pool)
                .await?;
            read
        };
        let owner = BlobOwner::Profile(env.fam.profile("lucia"));
        assert!(env.blobs.exists(owner, &sha), "{case}");

        if expired {
            sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
                .bind(id)
                .execute(pool)
                .await?;
            assert_eq!(jobs::reap_expired(pool).await?, 1, "{case}");
        } else {
            let lost = jobs::JobError::permanent("the connection was lost after the commit");
            jobs::fail(pool, &last, &lost, &env.ctx.worker_id).await?;
        }
        let (state, result, error): (String, Value, Option<String>) =
            sqlx::query_as("select state, result, last_error from job where id = $1")
                .bind(id)
                .fetch_one(pool)
                .await?;
        let told: i64 = sqlx::query_scalar("select count(*) from review_item where kind = 'job_failed'")
            .fetch_one(pool)
            .await?;
        let (ended, items) = if saved { ("done", 0) } else { ("dead", 1) };
        assert_eq!((state.as_str(), told), (ended, items), "{case}: {error:?}");
        assert_eq!((result, error.is_none()), (answer, saved), "{case}");
        jobs::drain(&env.ctx, "core", 5, Some(&[REMOVE_UPLOAD_JOB.to_string()])).await?;
        assert!(!env.blobs.exists(owner, &sha), "{case}: the ZIP is still there");
    }
    Ok(())
}

/// An export whose readings another export's retraction brings back: imported once, its import mark cleared.
struct Stored {
    kind: String,
    doc: Uuid,
    /// Its stored readings file.
    sha: String,
    /// How many readings its first import stored.
    readings: i64,
}

impl Stored {
    async fn new(env: &Env, archive: &[u8]) -> anyhow::Result<Stored> {
        let pool = &env.db.pool;
        let profile = env.fam.profile("lucia");
        let file = StoredFile {
            filename: "export.zip".into(),
            sha256: env.blobs.put_bytes(BlobOwner::Profile(profile), archive)?,
            size: archive.len() as i64,
        };
        let mut conn = pool.acquire().await?;
        let answer = dispatch_upload(&mut conn, &env.blobs, env.fam.household_id, profile, &[file], None).await?;
        drop(conn);
        let id = answer["items"][0]["job_id"].as_i64().expect("import job");
        let out = result(env, id).await?;
        let doc: Uuid = out["document_id"].as_str().expect("document").parse()?;
        let kind: String = sqlx::query_scalar("select kind from job where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?;
        let sha: String = sqlx::query_scalar(
            "update document set flags = flags - 'import' where id = $1 returning encode(blob_sha256, 'hex')",
        )
        .bind(doc)
        .fetch_one(pool)
        .await?;
        let readings = sqlx::query("delete from wearable_sample where document_id = $1")
            .bind(doc)
            .execute(pool)
            .await?
            .rows_affected();
        assert!(readings > 0, "{kind}: the first import stored nothing");
        Ok(Stored {
            kind,
            doc,
            sha,
            readings: i64::try_from(readings)?,
        })
    }

    /// Queue its import again as a retraction does. None when one is queued already.
    async fn queue(&self, env: &Env) -> anyhow::Result<Option<i64>> {
        let key = format!("{}:reimport:{}", self.kind, self.doc);
        let payload = json!({"document_id": self.doc.to_string()});
        let mut conn = env.db.pool.acquire().await?;
        Ok(ownhealth_ingest_structured::retract::queue_after(&mut conn, &self.kind, &key, &payload).await?)
    }

    /// Queue its import with `attempts` attempts, and claim it.
    async fn claim(&self, env: &Env, attempts: i32) -> anyhow::Result<jobs::Job> {
        let id = self.queue(env).await?.expect("queued import");
        sqlx::query("update job set max_attempts = $2 where id = $1")
            .bind(id)
            .bind(attempts)
            .execute(&env.db.pool)
            .await?;
        self.take(env).await
    }

    async fn take(&self, env: &Env) -> anyhow::Result<jobs::Job> {
        let kinds = [self.kind.clone()];
        let job = jobs::claim(&env.db.pool, "core", &env.ctx.worker_id, Some(&kinds)).await?;
        Ok(job.expect("claimed import"))
    }

    /// Whether the document is marked imported, and how many readings it has.
    async fn state(&self, env: &Env) -> anyhow::Result<(bool, i64)> {
        Ok(sqlx::query_as(
            "select d.flags ? 'import', (select count(*) from wearable_sample w where w.document_id = d.id) \
             from document d where d.id = $1",
        )
        .bind(self.doc)
        .fetch_one(&env.db.pool)
        .await?)
    }
}

/// The worker of job `id` is gone: its lease ends and the reaper takes it.
async fn reap(env: &Env, id: i64) -> R {
    sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
        .bind(id)
        .execute(&env.db.pool)
        .await?;
    assert_eq!(jobs::reap_expired(&env.db.pool).await?, 1);
    Ok(())
}

/// Runs pass after pass of the reaper until job `id` has ended. A pass waits only a moment for a profile or a document
/// that somebody holds and leaves the job to the next one. So while one is held, nearly always a pass waits for it.
async fn reap_until_ended(pool: &sqlx::PgPool, id: i64) -> R {
    loop {
        jobs::reap_expired(pool).await?;
        let ended: bool = sqlx::query_scalar("select state in ('done', 'dead') from job where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?;
        if ended {
            return Ok(());
        }
    }
}

/// The state and result of job `id`, and how many items tell somebody that an import failed.
async fn ended(env: &Env, id: i64) -> anyhow::Result<(String, Option<Value>, i64)> {
    Ok(sqlx::query_as(
        "select state, result, (select count(*) from review_item where kind = 'job_failed') from job where id = $1",
    )
    .bind(id)
    .fetch_one(&env.db.pool)
    .await?)
}

/// A stored export is imported again, and the worker stops on the last attempt after the commit that saved the
/// readings, or fails there: the job is done and nobody is told that it failed. Without the commit it ends dead,
/// and the document stays without its import mark. Its readings file stays in every case.
#[tokio::test]
async fn a_last_attempt_that_saved_a_stored_export_again_ends_done() -> R {
    let exports: [(&str, &[u8]); 3] = [
        (
            "import.garmin_zip",
            include_bytes!("../../../../fixtures/garmin/lucia-history.zip"),
        ),
        (
            "import.strava_zip",
            include_bytes!("../../../../fixtures/strava/lucia-history.zip"),
        ),
        (
            "import.fitbit_takeout",
            include_bytes!("../../../../fixtures/fitbit/legacy.zip"),
        ),
    ];
    for (kind, archive) in exports {
        for (saved, expired) in [(true, true), (true, false), (false, true)] {
            let case = format!("{kind}, saved {saved}, expired {expired}");
            let env = Env::new().await?;
            let stored = Stored::new(&env, archive).await?;
            assert_eq!(stored.kind, kind);
            let last = stored.claim(&env, 1).await?;
            if saved {
                let handler = jobs::handler_for(kind).expect("import handler");
                let answer = handler(env.ctx.clone(), last.clone()).await?;
                assert!(answer.is_some(), "{case}");
            }
            if expired {
                reap(&env, last.id).await?;
            } else {
                let lost = jobs::JobError::permanent("the connection was lost after the commit");
                jobs::fail(&env.db.pool, &last, &lost, &env.ctx.worker_id).await?;
            }
            let (state, result, told) = ended(&env, last.id).await?;
            let (end, items, readings) = if saved {
                ("done", 0, stored.readings)
            } else {
                ("dead", 1, 0)
            };
            assert_eq!((state.as_str(), told), (end, items), "{case}");
            assert_eq!(result, None, "{case}: the stopped worker told no counts");
            assert_eq!(stored.state(&env).await?, (saved, readings), "{case}");
            jobs::drain(&env.ctx, "core", 5, Some(&[REMOVE_UPLOAD_JOB.to_string()])).await?;
            let owner = BlobOwner::Profile(env.fam.profile("lucia"));
            assert!(
                env.blobs.exists(owner, &stored.sha),
                "{case}: the readings file is gone"
            );
        }
    }
    Ok(())
}

/// The first attempt saved the readings and its worker stopped. Before the next one, a retraction of another
/// export clears the mark again and counts on this queued job. When its last attempt is lost before it imports,
/// the job ends dead: what the first attempt saved does not hide that the import is still owed.
#[tokio::test]
async fn a_result_of_an_earlier_attempt_does_not_hide_an_import_that_is_owed() -> R {
    let env = Env::new().await?;
    let stored = Stored::new(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
    let first = stored.claim(&env, 2).await?;
    let handler = jobs::handler_for(&stored.kind).expect("Garmin handler");
    handler(env.ctx.clone(), first.clone()).await?;
    assert_eq!(stored.state(&env).await?, (true, stored.readings));
    reap(&env, first.id).await?;
    assert_eq!(ended(&env, first.id).await?, ("queued".to_string(), None, 0));

    sqlx::query("update document set flags = flags - 'import' where id = $1")
        .bind(stored.doc)
        .execute(&env.db.pool)
        .await?;
    assert_eq!(stored.queue(&env).await?, None, "the queued job is enough");
    sqlx::query("update job set run_after = now() where id = $1")
        .bind(first.id)
        .execute(&env.db.pool)
        .await?;
    let last = stored.take(&env).await?;
    assert_eq!((last.id, last.attempts), (first.id, last.max_attempts));
    reap(&env, last.id).await?;
    assert_eq!(ended(&env, last.id).await?, ("dead".to_string(), None, 1));
    Ok(())
}

/// The export was retracted while its import waited, so the run brings nothing back. That is all it had to do,
/// so a worker that stops after it leaves no failed import.
#[tokio::test]
async fn a_run_for_an_export_retracted_meanwhile_ends_done() -> R {
    let env = Env::new().await?;
    let stored = Stored::new(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(stored.doc)
        .execute(&env.db.pool)
        .await?;
    let last = stored.claim(&env, 1).await?;
    let handler = jobs::handler_for(&stored.kind).expect("Garmin handler");
    let answer = handler(env.ctx.clone(), last.clone()).await?;
    assert_eq!(answer.as_ref().expect("result")["reasons"]["retracted"], 1);
    reap(&env, last.id).await?;
    assert_eq!(ended(&env, last.id).await?, ("done".to_string(), None, 0));
    assert_eq!(stored.state(&env).await?, (false, 0));
    Ok(())
}

/// The export moved on to another profile while its import waited. The later move queued a run of its own, so this
/// one has nothing to do, and a worker that stops there leaves no failed import.
#[tokio::test]
async fn a_run_for_an_export_that_moved_on_ends_done() -> R {
    let env = Env::new().await?;
    let stored = Stored::new(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
    let id = stored.queue(&env).await?.expect("queued import");
    sqlx::query(
        "update job set max_attempts = 1, payload = payload || jsonb_build_object('profile_id', $2::text) \
         where id = $1",
    )
    .bind(id)
    .bind(env.fam.profile("lucia").to_string())
    .execute(&env.db.pool)
    .await?;
    let last = stored.take(&env).await?;
    sqlx::query("update document set profile_id = $2 where id = $1")
        .bind(stored.doc)
        .bind(env.fam.profile("alex"))
        .execute(&env.db.pool)
        .await?;
    let handler = jobs::handler_for(&stored.kind).expect("Garmin handler");
    let answer = handler(env.ctx.clone(), last.clone()).await?;
    assert_eq!(answer.expect("result")["reasons"]["moved"], 1);
    reap(&env, last.id).await?;
    assert_eq!(ended(&env, last.id).await?, ("done".to_string(), None, 0));
    assert_eq!(stored.state(&env).await?, (false, 0));
    Ok(())
}

/// A job names a document that another kind of import stored. Its own import refuses that document, so the job ends
/// dead: also when the other import marked it, when it was retracted, and when it is on another profile than the job
/// names. The worker's own report keeps its reason.
#[tokio::test]
async fn a_document_of_another_import_never_ends_a_job_as_done() -> R {
    let garmin: &[u8] = include_bytes!("../../../../fixtures/garmin/lucia-history.zip");
    let strava: &[u8] = include_bytes!("../../../../fixtures/strava/lucia-history.zip");
    let fitbit: &[u8] = include_bytes!("../../../../fixtures/fitbit/legacy.zip");
    for (archive, kind, label) in [
        (fitbit, "import.garmin_zip", "Garmin Connect"),
        (garmin, "import.strava_zip", "Strava"),
        (strava, "import.fitbit_takeout", "Fitbit"),
    ] {
        let env = Env::new().await?;
        let pool = &env.db.pool;
        let mut stored = Stored::new(&env, archive).await?;
        assert_ne!(stored.kind, kind);
        stored.kind = kind.into();
        for (status, marked, slug) in [
            ("active", true, "lucia"),
            ("active", false, "alex"),
            ("retracted", false, "lucia"),
        ] {
            sqlx::query(
                "update document set status = $2, profile_id = $3, \
                 flags = case when $4 then flags || '{\"import\": {}}' else flags - 'import' end where id = $1",
            )
            .bind(stored.doc)
            .bind(status)
            .bind(env.fam.profile(slug))
            .bind(marked)
            .execute(pool)
            .await?;
            for expired in [false, true] {
                let case = format!("{kind}, {status}, marked {marked}, on {slug}, expired {expired}");
                let id = stored.queue(&env).await?.expect("queued import");
                sqlx::query(
                    "update job set max_attempts = 1, payload = payload || jsonb_build_object('profile_id', $2::text) \
                     where id = $1",
                )
                .bind(id)
                .bind(env.fam.profile("lucia").to_string())
                .execute(pool)
                .await?;
                let job = stored.take(&env).await?;
                let reason = if expired {
                    reap(&env, job.id).await?;
                    "lease expired: the worker died mid-job".to_string()
                } else {
                    let handler = jobs::handler_for(kind).expect("import handler");
                    let why = handler(env.ctx.clone(), job.clone())
                        .await
                        .expect_err("another import's document");
                    jobs::fail(pool, &job, &why, &env.ctx.worker_id).await?;
                    format!("the {label} document is gone")
                };
                let (state, error): (String, Option<String>) =
                    sqlx::query_as("select state, last_error from job where id = $1")
                        .bind(job.id)
                        .fetch_one(pool)
                        .await?;
                assert_eq!(state, "dead", "{case}: {error:?}");
                assert!(error.is_some_and(|e| e.ends_with(&reason)), "{case}");
            }
        }
    }
    Ok(())
}

/// The lease of the last attempt is over while its import still holds the document. The job stays running and the
/// queue report tells of it. A later pass ends it by what the import left: done when it was saved, dead when not.
#[tokio::test]
async fn an_import_that_is_still_open_keeps_its_job_running() -> R {
    use ownhealth_core::queue_health::{State, check};
    for saved in [true, false] {
        let env = Env::new().await?;
        let pool = &env.db.pool;
        let stored = Stored::new(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
        let job = stored.claim(&env, 1).await?;
        let mut import = pool.begin().await?;
        sqlx::query("update document set flags = flags || '{\"import\": {}}' where id = $1")
            .bind(stored.doc)
            .execute(&mut *import)
            .await?;
        sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
            .bind(job.id)
            .execute(pool)
            .await?;
        assert_eq!(jobs::reap_expired(pool).await?, 0, "saved {saved}: it ended too early");
        let waits = ended(&env, job.id).await?;
        assert_eq!(waits, ("running".to_string(), None, 0), "saved {saved}");
        let report = check(&mut *pool.acquire().await?).await?;
        let kind = report.kinds.iter().find(|k| k.kind == stored.kind).expect("its kind");
        assert_eq!((kind.state, kind.expired), (State::Stalled, 1), "saved {saved}");

        let (end, items) = if saved {
            import.commit().await?;
            ("done", 0)
        } else {
            import.rollback().await?;
            ("dead", 1)
        };
        reap(&env, job.id).await?;
        assert_eq!(
            ended(&env, job.id).await?,
            (end.to_string(), None, items),
            "saved {saved}"
        );
    }
    Ok(())
}

/// The failure of a last attempt is recorded and its item is still owed when the import is saved after all. The pass that
/// would file the item asks the document, as the end of a running job does. An import that was not saved gets its item.
#[tokio::test]
async fn an_import_saved_before_its_item_was_filed_ends_done() -> R {
    for (saved, end) in [(true, ("done", None, 0)), (false, ("dead", None, 1))] {
        let env = Env::new().await?;
        let pool = &env.db.pool;
        let stored = Stored::new(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
        let job = stored.claim(&env, 1).await?;
        sqlx::query(
            "update job set state = 'failed', last_error = 'JobError: lease expired', finished_at = now(), \
             locked_by = null, locked_until = null where id = $1",
        )
        .bind(job.id)
        .execute(pool)
        .await?;
        if saved {
            let handler = jobs::handler_for(&stored.kind).expect("Garmin handler");
            handler(env.ctx.clone(), job.clone()).await?.expect("Garmin result");
        }
        assert_eq!(stored.state(&env).await?.0, saved);
        assert_eq!(jobs::reap_expired(pool).await?, 1, "saved {saved}");
        let (state, result, items) = ended(&env, job.id).await?;
        assert_eq!((state.as_str(), result, items), end, "saved {saved}");
    }
    Ok(())
}

/// A worker reports its failure while the transaction it gave up still holds the document for a moment. The job ends
/// with the error the worker reports, and does not wait for its lease to run out. That transaction ends only when the
/// report is seen to wait for it. The wait is short, so a slow machine can miss its end: one of five reports has to end
/// its job by itself.
#[tokio::test]
async fn a_worker_waits_a_moment_to_tell_why_its_import_failed() -> R {
    let mut ends = Vec::new();
    while !ends.contains(&"dead") {
        assert!(ends.len() < 5, "no report waited for the document: {ends:?}");
        ends.push(report_beside_a_given_up_import().await?);
    }
    Ok(())
}

/// The state in which the report of the worker leaves its job: `failed` when it gave up its wait.
async fn report_beside_a_given_up_import() -> anyhow::Result<&'static str> {
    let env = Env::new().await?;
    let pool = &env.db.pool;
    let stored = Stored::new(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
    let job = stored.claim(&env, 1).await?;
    let mut given_up = pool.begin().await?;
    sqlx::query("select id from document where id = $1 for update")
        .bind(stored.doc)
        .execute(&mut *given_up)
        .await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *given_up)
        .await?;
    let (workers, failed, worker) = (pool.clone(), job.clone(), env.ctx.worker_id.clone());
    let report = tokio::spawn(async move {
        let why = jobs::JobError::permanent("the stored readings are damaged");
        jobs::fail(&workers, &failed, &why, &worker).await
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    let seen = loop {
        let waits: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
        )
        .bind(holder)
        .fetch_one(pool)
        .await?;
        if waits || report.is_finished() {
            break waits;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the report neither waited for the document nor ended in 20 s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    given_up.rollback().await?;
    let end = report.await??;
    assert!(
        seen || end == "failed",
        "the report did not ask for the document: {end}"
    );
    let error: Option<String> = sqlx::query_scalar("select last_error from job where id = $1")
        .bind(job.id)
        .fetch_one(pool)
        .await?;
    let error = error.expect("an error");
    assert!(error.ends_with("the stored readings are damaged"), "{error}");
    Ok(end)
}

/// Somebody holds the document for longer than any time limit of the queue while a worker reports why its import
/// failed. The reason is on the job at once, and the worker goes on to its next job. The pass after the document is
/// free ends this one: dead with that reason, or done when the other transaction saved the import. An attempt that is
/// not the last one is queued again without any wait.
#[tokio::test]
async fn a_worker_keeps_its_reason_however_long_the_document_is_held() -> R {
    let reason = "the stored readings are damaged";
    let early = jobs::JobError::permanent(reason);
    let last = jobs::JobError::retry(reason);
    for (what, attempts, why) in [("an early attempt", 3, early), ("the last attempt", 1, last.clone())] {
        for saved in [false, true] {
            let case = format!("{what}, saved {saved}");
            let env = Env::new().await?;
            let pool = &env.db.pool;
            let stored = Stored::new(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
            let job = stored.claim(&env, attempts).await?;
            let mut holder = pool.begin().await?;
            sqlx::query("update document set flags = flags || '{\"import\": {}}' where id = $1")
                .bind(stored.doc)
                .execute(&mut *holder)
                .await?;
            let id = job.id;
            let report = jobs::fail(pool, &job, &why, &env.ctx.worker_id);
            let report = tokio::time::timeout(LIMIT, report).await;
            assert!(
                matches!(report, Ok(Ok("failed"))),
                "{case}: the worker waited for the document: {report:?}"
            );
            assert_eq!(jobs::reap_expired(pool).await?, 0, "{case}: the document is still held");
            let told = "select state, last_error from job where id = $1";
            let (state, error): (String, Option<String>) = sqlx::query_as(told).bind(id).fetch_one(pool).await?;
            assert_eq!(state, "failed", "{case}: {error:?}");
            assert!(error.is_some_and(|e| e.ends_with(reason)), "{case}");

            let end = if saved {
                holder.commit().await?;
                "done"
            } else {
                holder.rollback().await?;
                "dead"
            };
            assert_eq!(jobs::reap_expired(pool).await?, 1, "{case}");
            let (state, error): (String, Option<String>) = sqlx::query_as(told).bind(id).fetch_one(pool).await?;
            assert_eq!(state, end, "{case}");
            let items: Vec<String> =
                sqlx::query_scalar("select payload->>'error' from review_item where kind = 'job_failed'")
                    .fetch_all(pool)
                    .await?;
            if saved {
                assert_eq!((error, items.len()), (None, 0), "{case}");
            } else {
                assert!(error.is_some_and(|e| e.ends_with(reason)), "{case}");
                assert!(matches!(&items[..], [e] if e.ends_with(reason)), "{case}: {items:?}");
            }
        }
    }

    let env = Env::new().await?;
    let stored = Stored::new(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
    let job = stored.claim(&env, 3).await?;
    let mut holder = env.db.pool.begin().await?;
    sqlx::query("select id from document where id = $1 for update")
        .bind(stored.doc)
        .execute(&mut *holder)
        .await?;
    let report = jobs::fail(&env.db.pool, &job, &last, &env.ctx.worker_id);
    assert_eq!(tokio::time::timeout(LIMIT, report).await??, "queued");
    holder.rollback().await?;
    Ok(())
}

/// The import does not wait for its job's row, also not for one that is only being updated: who holds that row can
/// wait for the document, which the import holds. It stores its readings, and when the worker stops there the
/// document tells that the job is done.
#[tokio::test]
async fn a_stored_export_never_waits_for_who_holds_its_job() -> R {
    for held in [
        "select id from job where id = $1 for update",
        "update job set locked_until = locked_until where id = $1",
    ] {
        let env = Env::new().await?;
        let stored = Stored::new(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
        let job = stored.claim(&env, 1).await?;
        let mut holder = env.db.pool.begin().await?;
        let rows = sqlx::query(held).bind(job.id).execute(&mut *holder).await?;
        assert_eq!(rows.rows_affected(), 1, "{held}");
        let handler = jobs::handler_for(&stored.kind).expect("Garmin handler");
        let run = handler(env.ctx.clone(), job.clone());
        let ran = tokio::time::timeout(std::time::Duration::from_secs(20), run).await;
        assert!(ran.is_ok(), "the import waited for its job's row: {held}");
        assert!(ran??.is_some(), "{held}");
        holder.rollback().await?;
        assert_eq!(stored.state(&env).await?, (true, stored.readings), "{held}");
        assert_eq!(ended(&env, job.id).await?, ("running".to_string(), None, 0), "{held}");
        reap(&env, job.id).await?;
        assert_eq!(ended(&env, job.id).await?, ("done".to_string(), None, 0), "{held}");
    }
    Ok(())
}

async fn steps(env: &Env) -> anyhow::Result<Vec<(String, f32, Uuid)>> {
    Ok(sqlx::query_as(
        "select to_char(t at time zone 'UTC', 'YYYY-MM-DD'), v, document_id from wearable_sample \
         where profile_id = $1 and metric = 'steps' order by t",
    )
    .bind(env.fam.profile("lucia"))
    .fetch_all(&env.db.pool)
    .await?)
}

#[tokio::test]
async fn retracting_an_older_export_keeps_the_days_a_newer_export_also_holds() -> R {
    let env = Env::new().await?;
    let old = zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?;
    let new = zip(&[(UDS, &uds(&[("2024-01-04", 6200), ("2024-01-05", 7000)]))])?;
    let (a, _) = upload(&env, &old).await?;
    let old_doc: Uuid = result(&env, a).await?["document_id"]
        .as_str()
        .expect("document")
        .parse()?;
    let (b, _) = upload(&env, &new).await?;
    let newer = result(&env, b).await?;
    assert_eq!(newer["reasons"]["duplicate"], 1, "{newer}");
    let new_doc: Uuid = newer["document_id"].as_str().expect("document").parse()?;

    let mut tx = env.db.pool.begin().await?;
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut tx, old_doc, "test").await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(old_doc)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    jobs::drain(&env.ctx, "core", 5, None).await?;
    assert_eq!(
        steps(&env).await?,
        [
            ("2024-01-04".to_string(), 6200.0, new_doc),
            ("2024-01-05".to_string(), 7000.0, new_doc)
        ]
    );
    // the newer export keeps its summary of the file
    let flags: Value = sqlx::query_scalar("select flags from document where id = $1")
        .bind(new_doc)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(flags["garmin"]["files_imported"], 1, "{flags}");
    assert_eq!(flags["import"]["accepted"], 1, "{flags}");
    Ok(())
}

async fn jan4_steps_coverage(env: &Env) -> anyhow::Result<Option<f32>> {
    Ok(sqlx::query_scalar(
        "select coverage from wearable_rollup where profile_id = $1 and metric = 'steps' and bucket = 'day' \
         and t = '2024-01-04T00:00:00Z'",
    )
    .bind(env.fam.profile("lucia"))
    .fetch_optional(&env.db.pool)
    .await?)
}

#[tokio::test]
async fn a_finished_export_closes_a_day_first_imported_while_open() -> R {
    let env = Env::new().await?;
    let profile = env.fam.profile("lucia");
    let (a, _) = upload(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
    let old_doc: Uuid = result(&env, a).await?["document_id"]
        .as_str()
        .expect("document")
        .parse()?;
    // the first export was taken while the day was still going on: its total has no end yet
    let mut conn = env.db.pool.acquire().await?;
    sqlx::query("update wearable_sample set t_end = null where profile_id = $1 and metric = 'steps'")
        .bind(profile)
        .execute(&mut *conn)
        .await?;
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut conn, profile, None, None).await?;
    drop(conn);
    let open = jan4_steps_coverage(&env).await?.expect("open day rollup");
    assert!(open < 1.0, "{open}");

    // a later export holds the same day, finished, with its final total. It is another file: the same
    // bytes again would be the same document, and retracting it would retract the first export too.
    let (b, _) = upload(&env, &zip(&[(UDS, &uds(&[("2024-01-04", 8100)]))])?).await?;
    let new_doc: Uuid = result(&env, b).await?["document_id"]
        .as_str()
        .expect("document")
        .parse()?;
    assert_ne!(new_doc, old_doc);
    let ended: Vec<(bool, f32, Uuid)> = sqlx::query_as(
        "select t_end is not null, v, document_id from wearable_sample where profile_id = $1 and metric = 'steps'",
    )
    .bind(profile)
    .fetch_all(&env.db.pool)
    .await?;
    assert_eq!(ended, [(true, 8100.0, new_doc)]);
    assert_eq!(jan4_steps_coverage(&env).await?, Some(1.0));

    // retracting the export that finished the day imports the earlier export again: its total comes back
    let mut tx = env.db.pool.begin().await?;
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut tx, new_doc, "test").await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(new_doc)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    jobs::drain(&env.ctx, "core", 5, None).await?;
    assert_eq!(steps(&env).await?, [("2024-01-04".to_string(), 6200.0, old_doc)]);
    Ok(())
}

#[tokio::test]
async fn an_archive_with_two_members_of_one_name_is_refused() -> R {
    let env = Env::new().await?;
    let other = UDS.replace("UDSFile_1", "UDSFile_2");
    let mut archive = zip(&[
        (UDS, &uds(&[("2024-01-04", 6200)])),
        (&other, &uds(&[("2024-01-04", 9999)])),
    ])?;
    // the writer refuses a repeated name: rename the second member in its local and central headers
    let (from, to) = (b"UDSFile_2.json", b"UDSFile_1.json");
    let mut renamed = 0;
    for at in 0..archive.len() - from.len() {
        if &archive[at..at + from.len()] == from {
            archive[at..at + from.len()].copy_from_slice(to);
            renamed += 1;
        }
    }
    assert_eq!(renamed, 2);
    let (id, _) = upload(&env, &archive).await?;
    let (state, _, error) = outcome(&env, id).await?;
    assert_ne!(state, "done");
    assert!(
        error.as_deref().is_some_and(|e| e.contains("garmin_zip_unreadable")),
        "{error:?}"
    );
    assert!(steps(&env).await?.is_empty());
    Ok(())
}

/// Backends of this test's database waiting for a lock.
async fn lock_waiters(env: &Env) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'",
    )
    .fetch_one(&env.db.pool)
    .await?)
}

/// Wait until `n` backends wait for a lock, or `done` says the one being waited for finished.
async fn until_waiting(env: &Env, n: i64, done: impl Fn() -> bool) -> anyhow::Result<()> {
    for _ in 0..500 {
        if done() || lock_waiters(env).await? >= n {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    anyhow::bail!("nothing waited for a lock")
}

/// The three-way cycle of an arrival, an import that holds its export key, and a queued removal.
/// An arrival of a Garmin archive used to claim its bytes first and ask for the export key after: it
/// waited for an import that held the key, the import asked for the same file's claim behind a removal
/// queued for it exclusively, and the removal waited for the arrival's claim (PostgreSQL 40P01). The
/// arrival now takes the export key before it claims the bytes (`arrive::store_arrival`), so all three
/// finish.
#[tokio::test]
async fn an_arrival_an_import_holding_its_key_and_a_removal_do_not_deadlock() -> R {
    use ownhealth_core::blobs::{ClaimMode, Claimed, claim};
    use ownhealth_core::lock_set::BlobMode;
    let env = Env::new().await?;
    let profile = env.fam.profile("lucia");
    let owner = BlobOwner::Profile(profile);
    let archive = zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?;
    let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&archive));
    // the import: it holds the profile's Garmin export key
    let mut import = env.db.pool.begin().await?;
    ownhealth_core::documents::lock_exports(&mut import, profile, "garmin").await?;
    // the arrival of the same archive
    let arrival = {
        let (pool, blobs, archive, household) = (
            env.db.pool.clone(),
            env.blobs.clone(),
            archive.clone(),
            env.fam.household_id,
        );
        tokio::spawn(async move {
            let mut tx = pool.begin().await?;
            let (sha, size) =
                ownhealth_core::arrive::store_arrival(&mut tx, &blobs, profile, Some("garmin.zip"), archive).await?;
            let arrived = arrive(
                &mut tx,
                &blobs,
                &Arrival {
                    filename: Some("garmin.zip"),
                    ..Arrival::new(household, profile, "folder", &sha, i64::try_from(size)?)
                },
            )
            .await?;
            tx.commit().await?;
            anyhow::Ok(arrived)
        })
    };
    until_waiting(&env, 1, || arrival.is_finished()).await?;
    // a removal of the profile's copy of the same bytes, queued exclusively
    let removal = {
        let (pool, sha) = (env.db.pool.clone(), sha.clone());
        tokio::spawn(async move {
            let mut tx = pool.begin().await?;
            let claimed = matches!(
                claim(&mut tx, owner, &sha, ClaimMode::Remove).await?,
                Claimed::Remove(_)
            );
            tx.commit().await?;
            anyhow::Ok(claimed)
        })
    };
    until_waiting(&env, 2, || removal.is_finished()).await?;
    // the import asks for the file's claim
    let asked = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        ownhealth_core::lock_set::lock_blob(&mut import, profile, &sha, BlobMode::Shared),
    )
    .await;
    let asked = asked.map_err(|_| anyhow::anyhow!("the import waited 20 s for the file's claim"))?;
    asked.map_err(|e| anyhow::anyhow!("the import's claim failed: {e}"))?;
    import.commit().await?;
    let removed = tokio::time::timeout(std::time::Duration::from_secs(20), removal).await???;
    assert!(removed, "the removal claimed the copy");
    let arrived = tokio::time::timeout(std::time::Duration::from_secs(20), arrival).await???;
    assert!(matches!(arrived, Arrived::Queued { .. }), "{arrived:?}");
    Ok(())
}

/// A daily summary file whose days start at local midnight `offset` hours east of UTC.
fn uds_at(offset: i64, days: &[(&str, i64)]) -> Vec<u8> {
    let rows: Vec<String> = days
        .iter()
        .map(|(d, s)| {
            let day = chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").expect("fixture date");
            let gmt = day.and_hms_opt(0, 0, 0).expect("midnight") - chrono::Duration::hours(offset);
            format!(
                r#"{{"calendarDate":"{d}","totalSteps":{s},"wellnessStartTimeGmt":"{}","wellnessStartTimeLocal":"{d}T00:00:00.0"}}"#,
                gmt.format("%Y-%m-%dT%H:%M:%S.0")
            )
        })
        .collect();
    format!("[{}]", rows.join(",")).into_bytes()
}

/// Each stored day of steps by its local date, with its value, and the day rollup's total for it.
async fn local_steps(env: &Env) -> anyhow::Result<Vec<(String, f32, Option<f32>)>> {
    Ok(sqlx::query_as(
        "select to_char((s.t at time zone 'UTC') + make_interval(mins => coalesce(s.tz_offset_min, 0)), 'YYYY-MM-DD'), \
         s.v, (select r.v_sum from wearable_rollup r where r.profile_id = s.profile_id and r.metric = 'steps' \
         and r.bucket = 'day' and r.source_id = s.source_id \
         and r.t = date_trunc('day', (s.t at time zone 'UTC') + make_interval(mins => coalesce(s.tz_offset_min, 0))) at time zone 'UTC') \
         from wearable_sample s where s.profile_id = $1 and s.metric = 'steps' order by s.t",
    )
    .bind(env.fam.profile("lucia"))
    .fetch_all(&env.db.pool)
    .await?)
}

async fn import(env: &Env, archive: &[u8]) -> anyhow::Result<Uuid> {
    let (id, _) = upload(env, archive).await?;
    Ok(result(env, id).await?["document_id"]
        .as_str()
        .expect("document")
        .parse()?)
}

#[tokio::test]
async fn a_later_export_corrects_a_day_an_earlier_one_held_unfinished() -> R {
    let env = Env::new().await?;
    // a snapshot taken during 4 January, then a full export two days later: the day is 8,000 steps
    import(&env, &zip(&[(UDS, &uds_at(1, &[("2024-01-04", 2000)]))])?).await?;
    let full = import(
        &env,
        &zip(&[(UDS, &uds_at(1, &[("2024-01-04", 8000), ("2024-01-05", 7000)]))])?,
    )
    .await?;
    assert_eq!(
        local_steps(&env).await?,
        [
            ("2024-01-04".to_string(), 8000.0, Some(8000.0)),
            ("2024-01-05".to_string(), 7000.0, Some(7000.0))
        ]
    );
    // a newer export read the day at another UTC offset (the watch was set to another zone): the day
    // is still one day, with the newer value, not two instants summed
    let moved = import(
        &env,
        &zip(&[(UDS, &uds_at(2, &[("2024-01-04", 8500), ("2024-01-06", 6000)]))])?,
    )
    .await?;
    assert_eq!(
        local_steps(&env).await?,
        [
            ("2024-01-04".to_string(), 8500.0, Some(8500.0)),
            ("2024-01-05".to_string(), 7000.0, Some(7000.0)),
            ("2024-01-06".to_string(), 6000.0, Some(6000.0))
        ]
    );
    // an older snapshot uploaded afterwards takes nothing back, at either instant
    import(&env, &zip(&[(UDS, &uds_at(1, &[("2024-01-04", 3000)]))])?).await?;
    assert_eq!(
        local_steps(&env).await?[0],
        ("2024-01-04".to_string(), 8500.0, Some(8500.0))
    );
    // retracting the newest export brings back the full export's day, the newest left
    let mut tx = env.db.pool.begin().await?;
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut tx, moved, "test").await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(moved)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    jobs::drain(&env.ctx, "core", 5, None).await?;
    assert_eq!(
        local_steps(&env).await?,
        [
            ("2024-01-04".to_string(), 8000.0, Some(8000.0)),
            ("2024-01-05".to_string(), 7000.0, Some(7000.0))
        ]
    );
    let owner: Uuid = sqlx::query_scalar(
        "select document_id from wearable_sample where profile_id = $1 and metric = 'steps' order by t limit 1",
    )
    .bind(env.fam.profile("lucia"))
    .fetch_one(&env.db.pool)
    .await?;
    assert_eq!(owner, full);
    Ok(())
}

#[tokio::test]
async fn a_legacy_export_without_latest_keeps_its_day_against_an_older_upload() -> R {
    let env = Env::new().await?;
    // A full export imported before exports kept their generation (no `garmin.latest` in its flags) or
    // day totals their end.
    let full = import(
        &env,
        &zip(&[(UDS, &uds_at(1, &[("2024-01-04", 8000), ("2024-01-05", 7000)]))])?,
    )
    .await?;
    sqlx::query("update document set flags = flags #- '{garmin,latest}' where id = $1")
        .bind(full)
        .execute(&env.db.pool)
        .await?;
    sqlx::query("update wearable_sample set t_end = null where document_id = $1")
        .bind(full)
        .execute(&env.db.pool)
        .await?;
    // Its Jan-5 total is no longer among its rows (another export took it since), so only its stored
    // readings file still says how new it is.
    sqlx::query("delete from wearable_sample where document_id = $1 and t > '2024-01-04T00:00:00Z'")
        .bind(full)
        .execute(&env.db.pool)
        .await?;
    // An older Jan-4-only snapshot uploaded after the upgrade must not overwrite the full export's Jan 4.
    // The next import gives the legacy export its generation from its own stored readings, once.
    import(&env, &zip(&[(UDS, &uds_at(1, &[("2024-01-04", 2000)]))])?).await?;
    assert_eq!(
        local_steps(&env).await?,
        [("2024-01-04".to_string(), 8000.0, Some(8000.0))]
    );
    let latest: Option<String> =
        sqlx::query_scalar("select flags -> 'garmin' ->> 'latest' from document where id = $1")
            .bind(full)
            .fetch_one(&env.db.pool)
            .await?;
    // its newest reading is the Jan-5 total, counted at its day's start (local midnight at +01:00)
    assert_eq!(latest.as_deref(), Some("2024-01-04T23:00:00Z"));
    Ok(())
}

const BIO: &str = "DI_CONNECT/DI-Connect-Wellness/123_userBioMetrics.json";

fn weights(at: &[(&str, i64)]) -> Vec<u8> {
    let rows: Vec<String> = at
        .iter()
        .map(|(t, grams)| {
            format!(
                r#"{{"metaData":{{"calendarDate":"{}"}},"weight":{{"weight":{grams},"timestampGMT":"{t}.0"}}}}"#,
                &t[..10]
            )
        })
        .collect();
    format!("[{}]", rows.join(",")).into_bytes()
}

async fn weight_at(env: &Env, t: &str) -> anyhow::Result<Option<f32>> {
    Ok(sqlx::query_scalar(
        "select v from wearable_sample where profile_id = $1 and metric = 'weight' and t = cast($2 as timestamptz)",
    )
    .bind(env.fam.profile("lucia"))
    .bind(t)
    .fetch_optional(&env.db.pool)
    .await?)
}

#[tokio::test]
async fn a_finished_day_total_does_not_make_an_export_newer_than_its_readings() -> R {
    let env = Env::new().await?;
    // a weigh-in in the morning and another in the evening
    import(
        &env,
        &zip(&[(
            BIO,
            &weights(&[("2024-01-04T08:00:00", 70000), ("2024-01-04T20:00:00", 71000)]),
        )])?,
    )
    .await?;
    // an earlier export: the morning weigh-in as it was then, and the day's steps. The day is over by
    // the import, so its total spans the day; that end is not a reading the export saw.
    import(
        &env,
        &zip(&[
            (UDS, &uds_at(1, &[("2024-01-04", 8000)])),
            (BIO, &weights(&[("2024-01-04T08:00:00", 69000)])),
        ])?,
    )
    .await?;
    assert_eq!(weight_at(&env, "2024-01-04T08:00:00Z").await?, Some(70.0));
    Ok(())
}

#[tokio::test]
async fn another_local_day_at_the_same_instant_is_a_collision_not_an_update() -> R {
    let env = Env::new().await?;
    // January 4 at -10:00 and January 5 at +14:00 both start at 2024-01-04 10:00 UTC
    import(&env, &zip(&[(UDS, &uds_at(-10, &[("2024-01-04", 8000)]))])?).await?;
    let (id, _) = upload(&env, &zip(&[(UDS, &uds_at(14, &[("2024-01-05", 5000)]))])?).await?;
    let out = result(&env, id).await?;
    assert_eq!(out["reasons"]["local_day_collision"], 1, "{out}");
    assert_eq!(
        local_steps(&env).await?,
        [("2024-01-04".to_string(), 8000.0, Some(8000.0))]
    );
    Ok(())
}

#[tokio::test]
async fn one_archive_holding_a_day_at_two_offsets_counts_it_once() -> R {
    let env = Env::new().await?;
    let (id, _) = upload(
        &env,
        &zip(&[
            (
                "DI_CONNECT/DI-Connect-Aggregator/UDSFile_1.json",
                &uds_at(1, &[("2024-01-04", 6000)]),
            ),
            (
                "DI_CONNECT/DI-Connect-Aggregator/UDSFile_2.json",
                &uds_at(2, &[("2024-01-04", 6500)]),
            ),
        ])?,
    )
    .await?;
    let out = result(&env, id).await?;
    assert_eq!(out["reasons"]["duplicate"], 1, "{out}");
    // the later file's total stands, and the day counts once
    assert_eq!(
        local_steps(&env).await?,
        [("2024-01-04".to_string(), 6500.0, Some(6500.0))]
    );
    Ok(())
}

#[tokio::test]
async fn a_daily_member_whose_name_holds_an_email_still_settles_its_day_by_local_date() -> R {
    let env = Env::new().await?;
    // The stored name of this member is redacted to `<email>`, which no longer says it is the daily
    // summary; the import still files it as day totals.
    let named = "DI_CONNECT/DI-Connect-Aggregator/UDSFile_2024 synthetic@example.org.json";
    import(&env, &zip(&[(named, &uds_at(1, &[("2024-01-04", 2000)]))])?).await?;
    // a later export saw that day at another offset: the same day, at another instant
    import(
        &env,
        &zip(&[(named, &uds_at(2, &[("2024-01-04", 8000), ("2024-01-05", 7000)]))])?,
    )
    .await?;
    assert_eq!(
        local_steps(&env).await?,
        [
            ("2024-01-04".to_string(), 8000.0, Some(8000.0)),
            ("2024-01-05".to_string(), 7000.0, Some(7000.0))
        ]
    );
    Ok(())
}

#[tokio::test]
async fn a_legacy_export_whose_readings_file_is_gone_does_not_block_another_import() -> R {
    let env = Env::new().await?;
    let profile = env.fam.profile("lucia");
    let full = import(
        &env,
        &zip(&[(UDS, &uds_at(1, &[("2024-01-04", 8000), ("2024-01-05", 7000)]))])?,
    )
    .await?;
    // imported before exports kept a generation, and its stored readings file has since been lost
    sqlx::query("update document set flags = flags #- '{garmin,latest}' where id = $1")
        .bind(full)
        .execute(&env.db.pool)
        .await?;
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(full)
        .fetch_one(&env.db.pool)
        .await?;
    assert!(env.blobs.delete(BlobOwner::Profile(profile), &sha)?);
    // another export: an older Jan 4 and a new Jan 6
    let (id, _) = upload(
        &env,
        &zip(&[(UDS, &uds_at(1, &[("2024-01-04", 2000), ("2024-01-06", 6000)]))])?,
    )
    .await?;
    let out = result(&env, id).await?;
    assert_eq!(out["reasons"]["legacy_export_unreadable"], 1, "{out}");
    // the job's result names the export it could not read, as the document's flags do
    assert_eq!(out["garmin"]["legacy_unreadable"], json!([full]), "{out}");
    let doc: Uuid = out["document_id"].as_str().expect("document").parse()?;
    let flagged: Value =
        sqlx::query_scalar("select flags -> 'garmin' -> 'legacy_unreadable' from document where id = $1")
            .bind(doc)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(flagged, json!([full]));
    // the export whose generation is unknown keeps its days; the new day arrives
    assert_eq!(
        local_steps(&env).await?,
        [
            ("2024-01-04".to_string(), 8000.0, Some(8000.0)),
            ("2024-01-05".to_string(), 7000.0, Some(7000.0)),
            ("2024-01-06".to_string(), 6000.0, Some(6000.0))
        ]
    );
    // it still has no generation, so a later import tries again once its file reads
    let latest: Option<String> =
        sqlx::query_scalar("select flags -> 'garmin' ->> 'latest' from document where id = $1")
            .bind(full)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(latest, None);
    Ok(())
}

#[tokio::test]
async fn two_local_days_at_one_instant_inside_one_archive_are_a_collision() -> R {
    let env = Env::new().await?;
    // January 4 at -10:00 and January 5 at +14:00 both start at 2024-01-04 10:00 UTC
    let (id, _) = upload(
        &env,
        &zip(&[
            (
                "DI_CONNECT/DI-Connect-Aggregator/UDSFile_1.json",
                &uds_at(-10, &[("2024-01-04", 8000)]),
            ),
            (
                "DI_CONNECT/DI-Connect-Aggregator/UDSFile_2.json",
                &uds_at(14, &[("2024-01-05", 5000)]),
            ),
        ])?,
    )
    .await?;
    let out = result(&env, id).await?;
    assert_eq!(out["reasons"]["local_day_collision"], 1, "{out}");
    assert_eq!(local_steps(&env).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_total_left_out_as_a_collision_retires_no_stored_day() -> R {
    let env = Env::new().await?;
    // January 3 at -10:00 (10:00Z) and January 4 at +01:00 (Jan 3, 23:00Z)
    import(
        &env,
        &zip(&[
            (
                "DI_CONNECT/DI-Connect-Aggregator/UDSFile_1.json",
                &uds_at(-10, &[("2024-01-03", 3000)]),
            ),
            (
                "DI_CONNECT/DI-Connect-Aggregator/UDSFile_2.json",
                &uds_at(1, &[("2024-01-04", 4000)]),
            ),
        ])?,
    )
    .await?;
    // a newer export: January 4 at +14:00 starts at January 3, 10:00Z, where January 3 is stored
    let (id, _) = upload(
        &env,
        &zip(&[(UDS, &uds_at(14, &[("2024-01-04", 4500), ("2024-01-05", 5000)]))])?,
    )
    .await?;
    let out = result(&env, id).await?;
    assert_eq!(out["reasons"]["local_day_collision"], 1, "{out}");
    // both stored days stay; the new day arrives
    assert_eq!(
        local_steps(&env).await?,
        [
            ("2024-01-03".to_string(), 3000.0, Some(3000.0)),
            ("2024-01-04".to_string(), 4000.0, Some(4000.0)),
            ("2024-01-05".to_string(), 5000.0, Some(5000.0))
        ]
    );
    Ok(())
}

#[tokio::test]
async fn an_impossible_sample_is_reported_with_its_reason_not_as_imported() -> R {
    let env = Env::new().await?;
    // a 25-hour night: its time in bed (1,500 minutes) is more than a day holds, so the store rejects
    // it, while the 7.5 hours asleep are kept
    let sleep = br#"[{"calendarDate":"2024-01-04","sleepStartTimestampGMT":"2024-01-03T05:00:00Z","sleepEndTimestampGMT":"2024-01-04T06:00:00Z","deepSleepSeconds":3600,"lightSleepSeconds":18000,"remSleepSeconds":5400}]"#;
    let archive = zip(&[
        (UDS, &uds(&[("2024-01-04", 6200)])),
        ("DI_CONNECT/DI-Connect-Wellness/123_sleepData.json", sleep),
    ])?;
    let (id, _) = upload(&env, &archive).await?;
    let result = result(&env, id).await?;
    assert_eq!(result["accepted"], json!(2), "{result}");
    assert_eq!(result["skipped"], json!(1), "{result}");
    assert_eq!(result["reasons"], json!({"invalid_value": 1}), "{result}");
    Ok(())
}

/// The bytes of a document's stored readings file, and its sha256.
async fn stored_file(env: &Env, doc: Uuid) -> anyhow::Result<(String, Vec<u8>)> {
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&env.db.pool)
        .await?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut env
            .blobs
            .open_seek(BlobOwner::Profile(env.fam.profile("lucia")), &sha)?,
        &mut bytes,
    )?;
    Ok((sha, bytes))
}

/// File `bytes` as the stored readings file of document `doc`.
async fn replace_stored_file(env: &Env, doc: Uuid, bytes: &[u8]) -> R {
    let sha = env
        .blobs
        .put_bytes(BlobOwner::Profile(env.fam.profile("lucia")), bytes)?;
    sqlx::query("update document set blob_sha256 = decode($2, 'hex') where id = $1")
        .bind(doc)
        .bind(sha)
        .execute(&env.db.pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_legacy_export_whose_readings_file_is_damaged_does_not_block_another_import() -> R {
    let env = Env::new().await?;
    let full = import(&env, &zip(&[(UDS, &uds_at(1, &[("2024-01-04", 8000)]))])?).await?;
    sqlx::query("update document set flags = flags #- '{garmin,latest}' where id = $1")
        .bind(full)
        .execute(&env.db.pool)
        .await?;
    // its stored readings file no longer reads as text: damaged on disk, the same on every retry
    let (_, mut bytes) = stored_file(&env, full).await?;
    bytes.extend_from_slice(b"\xff\xfe\n");
    replace_stored_file(&env, full, &bytes).await?;
    let (id, _) = upload(&env, &zip(&[(UDS, &uds_at(1, &[("2024-01-06", 6000)]))])?).await?;
    let out = result(&env, id).await?;
    assert_eq!(out["reasons"]["legacy_export_unreadable"], 1, "{out}");
    assert_eq!(
        local_steps(&env).await?,
        [
            ("2024-01-04".to_string(), 8000.0, Some(8000.0)),
            ("2024-01-06".to_string(), 6000.0, Some(6000.0))
        ]
    );
    Ok(())
}

#[tokio::test]
async fn the_same_archive_sent_again_keeps_the_place_of_its_first_upload() -> R {
    let env = Env::new().await?;
    let snapshot = zip(&[(UDS, &uds_at(1, &[("2024-01-04", 2000)]))])?;
    let first = import(&env, &snapshot).await?;
    // the snapshot was taken while 4 January was still going on: its readings file holds the day open
    let (_, bytes) = stored_file(&env, first).await?;
    let text = String::from_utf8(bytes)?;
    let closed = r#""end":"2024-01-04T23:00:00Z""#;
    assert_eq!(text.matches(closed).count(), 1, "{text}");
    replace_stored_file(&env, first, text.replace(closed, r#""end":null"#).as_bytes()).await?;
    sqlx::query("update wearable_sample set t_end = null where document_id = $1")
        .bind(first)
        .execute(&env.db.pool)
        .await?;
    // a corrected export of the finished day, uploaded after it
    let corrected = import(&env, &zip(&[(UDS, &uds_at(1, &[("2024-01-04", 8000)]))])?).await?;
    assert_eq!(
        local_steps(&env).await?,
        [("2024-01-04".to_string(), 8000.0, Some(8000.0))]
    );
    // the snapshot sent again: the day has ended since, so its readings differ and it files as a new
    // document, uploaded last. It is still the snapshot, older than the correction.
    let again = import(&env, &snapshot).await?;
    assert_ne!(again, first);
    assert_eq!(
        local_steps(&env).await?,
        [("2024-01-04".to_string(), 8000.0, Some(8000.0))]
    );
    let owner: Uuid = sqlx::query_scalar("select document_id from wearable_sample where metric = 'steps'")
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(owner, corrected);
    Ok(())
}

#[tokio::test]
async fn a_closed_total_takes_an_open_one_whose_export_saw_later_in_that_day() -> R {
    let env = Env::new().await?;
    // a snapshot taken during 4 January: the day's total still open, and a weigh-in at 11:00 UTC that
    // day as the export's newest reading
    let open = import(
        &env,
        &zip(&[
            (UDS, &uds_at(1, &[("2024-01-04", 2000)])),
            (BIO, &weights(&[("2024-01-04T11:00:00", 70000)])),
        ])?,
    )
    .await?;
    sqlx::query("update wearable_sample set t_end = null where document_id = $1 and metric = 'steps'")
        .bind(open)
        .execute(&env.db.pool)
        .await?;
    let latest: Option<String> =
        sqlx::query_scalar("select flags -> 'garmin' ->> 'latest' from document where id = $1")
            .bind(open)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(latest.as_deref(), Some("2024-01-04T11:00:00Z"));
    // an export of the finished day alone: its newest reading is the day's start, before the weigh-in,
    // so only the rule that a closed total finishes an open one lets it in
    import(&env, &zip(&[(UDS, &uds_at(1, &[("2024-01-04", 8000)]))])?).await?;
    assert_eq!(
        local_steps(&env).await?,
        [("2024-01-04".to_string(), 8000.0, Some(8000.0))]
    );
    Ok(())
}

#[tokio::test]
async fn a_closed_day_total_across_a_dst_change_settles_in_any_session_time_zone() -> R {
    use ownhealth_devices::store::{self, Conflict, Sample};
    let env = Env::new().await?;
    let profile = env.fam.profile("lucia");
    // 10 March 2024 at -05:00: New York's clocks went forward that night, so its calendar day after the
    // day's start ends 23 hours later, while the stored total spans 24 hours
    let doc = import(&env, &zip(&[(UDS, &uds_at(-5, &[("2024-03-10", 6000)]))])?).await?;
    let at = |t: &str| t.parse::<chrono::DateTime<chrono::Utc>>();
    let (source, t, t_end): (
        i16,
        chrono::DateTime<chrono::Utc>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as("select source_id, t, t_end from wearable_sample where profile_id = $1 and metric = 'steps'")
        .bind(profile)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(
        (t, t_end),
        (at("2024-03-10T05:00:00Z")?, Some(at("2024-03-11T05:00:00Z")?))
    );
    // the same day from a newer export that read it at -04:00, settled in a New York session
    let mut tx = env.db.pool.begin().await?;
    sqlx::query("set local time zone 'America/New_York'")
        .execute(&mut *tx)
        .await?;
    let day = Sample {
        metric: "steps",
        t: at("2024-03-10T04:00:00Z")?,
        t_end: Some(at("2024-03-11T04:00:00Z")?),
        v: 6500.0,
        tz: Some(-240),
        source,
    };
    let newer = Conflict::Newer {
        flag: "garmin",
        latest: at("2024-03-12T00:00:00Z")?,
    };
    let mut touched = store::Touched::default();
    let settled = store::settle_local_days(&mut tx, profile, doc, source, vec![day], newer, &mut touched).await?;
    let left: i64 = sqlx::query_scalar(
        "select count(*) from wearable_sample where profile_id = $1 and metric = 'steps' and t = $2",
    )
    .bind(profile)
    .bind(t)
    .fetch_one(&mut *tx)
    .await?;
    tx.rollback().await?;
    // the stored total of that day is found and retired, never left beside a second total of the day
    assert_eq!((settled.samples.len(), settled.same_day, left), (1, 0, 0));
    Ok(())
}

/// How long the tests below wait for something that must happen.
const LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// The last attempt of an import that a move of its document queued, so its payload names the profile. From here on
/// the sequence `item_tried` tells whether any review item was inserted, also when that insert waits or is undone.
async fn a_moved_export(env: &Env) -> anyhow::Result<(Uuid, jobs::Job)> {
    let pool = &env.db.pool;
    let stored = Stored::new(env, &zip(&[(UDS, &uds(&[("2024-01-04", 6200)]))])?).await?;
    let id = stored.queue(env).await?.expect("queued import");
    sqlx::query(
        "update job set max_attempts = 1, \
         payload = payload || jsonb_build_object('profile_id', $2::text, 'household_id', $3::text) where id = $1",
    )
    .bind(id)
    .bind(env.fam.profile("lucia").to_string())
    .bind(env.fam.household_id.to_string())
    .execute(pool)
    .await?;
    let job = stored.take(env).await?;
    sqlx::raw_sql(
        "create sequence item_tried; \
         create function item_tried() returns trigger language plpgsql as $$ begin \
           perform nextval('item_tried'); return new; end $$; \
         create trigger item_tried before insert on review_item for each row execute function item_tried()",
    )
    .execute(pool)
    .await?;
    Ok((stored.doc, job))
}

async fn item_tried(env: &Env) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar("select is_called from item_tried")
        .fetch_one(&env.db.pool)
        .await?)
}

/// The first locks of a profile deletion, as `household::delete_profile` takes them.
async fn begin_deletion(conn: &mut sqlx::PgConnection, profile: Uuid) -> R {
    use ownhealth_core::lock_set::{RowMode, lock_profiles};
    ownhealth_core::family::shared::lock_history_of_profile(&mut *conn, profile).await?;
    let own = std::collections::BTreeMap::from([(profile, RowMode::Update)]);
    lock_profiles(conn, &own, None).await?;
    Ok(())
}

async fn finish_deletion(mut deleting: sqlx::Transaction<'_, sqlx::Postgres>, profile: Uuid) -> R {
    let deleted =
        tokio::time::timeout(LIMIT, ownhealth_auth::household::delete_profile(&mut deleting, profile)).await?;
    deleted.map_err(|e| anyhow::anyhow!("the deletion failed: {e:?}"))?;
    deleting.commit().await?;
    Ok(())
}

/// Job `id` is dead, and its one item stays with the household and names neither the profile nor the document. It was
/// filed at the first try: an item that names a profile which is gone is refused, and a later pass would hide that.
async fn filed_after_the_deletion(env: &Env, id: i64) -> R {
    let state: String = sqlx::query_scalar("select state from job where id = $1")
        .bind(id)
        .fetch_one(&env.db.pool)
        .await?;
    let items: Vec<(Option<Uuid>, Option<Uuid>, Option<Uuid>)> =
        sqlx::query_as("select household_id, profile_id, document_id from review_item where kind = 'job_failed'")
            .fetch_all(&env.db.pool)
            .await?;
    assert_eq!(
        (state.as_str(), items),
        ("dead", vec![(Some(env.fam.household_id), None, None)])
    );
    let tries: i64 = sqlx::query_scalar("select last_value from item_tried")
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(tries, 1, "an item was refused before this one");
    Ok(())
}

/// A profile deletion locks the profile and then deletes its documents, and the item of a failed job refers to both. So
/// the job must ask for the profile while it holds nothing of the document, before it inserts the item: PostgreSQL may
/// check the item's document first. The deletion stops here until the job is seen to wait for it, and then ends.
async fn ends_beside_a_deletion(expired: bool) -> R {
    let env = Env::new().await?;
    let pool = &env.db.pool;
    let profile = env.fam.profile("lucia");
    let (doc, job) = a_moved_export(&env).await?;
    let id = job.id;
    if expired {
        sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
            .bind(id)
            .execute(pool)
            .await?;
    }
    let mut deleting = pool.begin().await?;
    begin_deletion(&mut deleting, profile).await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *deleting)
        .await?;
    let (workers, worker) = (pool.clone(), env.ctx.worker_id.clone());
    let ending = tokio::spawn(async move {
        if expired {
            reap_until_ended(&workers, id).await
        } else {
            let why = jobs::JobError::permanent("the stored readings are damaged");
            jobs::fail(&workers, &job, &why, &worker).await?;
            // the worker gives up its wait after a moment too, and leaves the job to the passes
            reap_until_ended(&workers, id).await
        }
    });
    let seen = tokio::time::timeout(LIMIT, async {
        loop {
            let waits: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waits || ending.is_finished() {
                return Ok::<_, sqlx::Error>(waits);
            }
        }
    })
    .await;
    assert!(
        matches!(seen, Ok(Ok(true))),
        "the job did not wait for the profile: {seen:?}"
    );
    assert!(!item_tried(&env).await?, "the item came before the profile");
    let free = sqlx::query("select id from document where id = $1 for update nowait")
        .bind(doc)
        .execute(&mut *deleting)
        .await;
    assert!(free.is_ok(), "the job still holds its document: {free:?}");
    finish_deletion(deleting, profile).await?;
    tokio::time::timeout(LIMIT, ending).await???;
    filed_after_the_deletion(&env, id).await
}

#[tokio::test]
async fn a_worker_that_fails_beside_a_profile_deletion_files_its_item() -> R {
    ends_beside_a_deletion(false).await
}

#[tokio::test]
async fn an_expired_import_beside_a_profile_deletion_files_its_item() -> R {
    ends_beside_a_deletion(true).await
}

/// The pass that files a missing item gives up its wait for the profile, so nobody has to see that wait: the sequence
/// tells afterwards that it asked for the profile first. The job stays `failed`, and the next pass files the item.
#[tokio::test]
async fn an_item_that_is_still_owed_beside_a_profile_deletion_is_filed_later() -> R {
    let env = Env::new().await?;
    let pool = &env.db.pool;
    let profile = env.fam.profile("lucia");
    let (_, job) = a_moved_export(&env).await?;
    sqlx::query(
        "update job set state = 'failed', last_error = 'PermanentJobError: damaged', finished_at = now(), \
         locked_by = null, locked_until = null where id = $1",
    )
    .bind(job.id)
    .execute(pool)
    .await?;
    let mut deleting = pool.begin().await?;
    begin_deletion(&mut deleting, profile).await?;
    assert_eq!(tokio::time::timeout(LIMIT, jobs::reap_expired(pool)).await??, 0);
    assert!(!item_tried(&env).await?, "the item came before the profile");
    finish_deletion(deleting, profile).await?;
    assert_eq!(jobs::reap_expired(pool).await?, 1);
    filed_after_the_deletion(&env, job.id).await
}
