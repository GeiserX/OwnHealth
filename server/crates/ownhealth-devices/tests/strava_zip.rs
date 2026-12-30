mod common;

use std::io::{Cursor, Write};

use common::{Env, R, stop_on_the_last_attempt};
use flate2::{Compression, write::GzEncoder};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::documents::{StoredFile, dispatch_upload};
use ownhealth_core::jobs;
use serde_json::Value;
use uuid::Uuid;
use zip::write::SimpleFileOptions;

const FIT: &[u8] = include_bytes!("../../../../fixtures/fit/lucia-run-gps.fit");
const GPX: &[u8] = br#"<gpx xmlns="http://www.topografix.com/GPX/1/1"
 xmlns:gpxtpx="http://www.garmin.com/xmlschemas/TrackPointExtension/v1"><trk><name>PRIVATE_ROUTE</name>
 <type>running</type><trkseg>
 <trkpt lat="40.123456" lon="-3.123456"><time>2024-01-08T08:00:01Z</time>
 <extensions><gpxtpx:TrackPointExtension><gpxtpx:hr>120</gpxtpx:hr></gpxtpx:TrackPointExtension></extensions></trkpt>
 <trkpt lat="40.124456" lon="-3.123458"><time>2024-01-08T08:00:50Z</time>
 <extensions><gpxtpx:TrackPointExtension><gpxtpx:hr>140</gpxtpx:hr></gpxtpx:TrackPointExtension></extensions></trkpt>
 </trkseg></trk></gpx>"#;
/// An indoor activity with no position. It is the last file of the test archive that imports, so the
/// route line must keep the GPS of the files read before it.
const TCX: &[u8] = br#"<TrainingCenterDatabase xmlns="http://www.garmin.com/xmlschemas/TrainingCenterDatabase/v2">
 <Activities><Activity Sport="Running"><Id>2024-01-09T08:00:00Z</Id>
 <Lap StartTime="2024-01-09T08:00:00Z"><TotalTimeSeconds>1800</TotalTimeSeconds>
 <DistanceMeters>4400</DistanceMeters><Calories>320</Calories>
 <Track><Trackpoint><Time>2024-01-09T08:00:15Z</Time>
 <HeartRateBpm><Value>147</Value></HeartRateBpm></Trackpoint></Track>
 </Lap></Activity></Activities></TrainingCenterDatabase>"#;

fn gzip(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

fn zip(members: &[(&str, &[u8])]) -> anyhow::Result<Vec<u8>> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in members {
        writer.start_file(*name, SimpleFileOptions::default())?;
        writer.write_all(bytes)?;
    }
    Ok(writer.finish()?.into_inner())
}

async fn upload(env: &Env, archive: &[u8]) -> anyhow::Result<(Value, String)> {
    let profile = env.fam.profile("lucia");
    let sha = env.blobs.put_bytes(BlobOwner::Profile(profile), archive)?;
    let mut conn = env.db.pool.acquire().await?;
    let answer = dispatch_upload(
        &mut conn,
        &env.blobs,
        env.fam.household_id,
        profile,
        &[StoredFile {
            filename: "strava.zip".into(),
            sha256: sha.clone(),
            size: archive.len() as i64,
        }],
        None,
    )
    .await?;
    assert_eq!(answer["items"][0]["kind"], "strava_zip", "{answer}");
    let id = answer["items"][0]["job_id"].as_i64().expect("Strava import job");
    drop(conn);
    jobs::drain(&env.ctx, "core", 5, None).await?;
    let (state, result, error): (String, Option<Value>, Option<String>) =
        sqlx::query_as("select state, result, last_error from job where id = $1")
            .bind(id)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(state, "done", "{error:?}");
    Ok((result.expect("Strava job result"), sha))
}

#[tokio::test]
async fn a_localized_export_projects_readings_and_accounts_for_missing_rows_and_files() -> R {
    let env = Env::new().await?;
    let archive = zip(&[
        ("export/activities/4.tcx.gz", &gzip(TCX)?),
        ("export/activities/3.gpx", GPX),
        ("export/activities/1.fit.gz", &gzip(FIT)?),
        ("export/activities/5.fit", b"unlisted file"),
        (
            "export/activities.csv",
            b"Identifiant,Activit\xc3\xa9,Activit\xc3\xa9,Fichier\r\n1,\"Un, deux\",Course,activities/1.fit.gz\r\n2,Missing,Course,\r\n3,Gpx,Course,activities/3.gpx\r\n4,Tcx,Course,activities/4.tcx.gz\r\n6,Missing,Course,activities/6.gpx\r\n",
        ),
    ])?;
    let (out, sha) = upload(&env, &archive).await?;
    let details = &out["strava"];
    assert_eq!(details["files_imported"], 3, "{out}");
    assert_eq!(details["gps_left_out"], true);
    assert_eq!(details["rows_without_file"], 2);
    assert_eq!(details["files_without_row"], 1);
    let doc: Uuid = out["document_id"].as_str().expect("document id").parse()?;
    let owner = BlobOwner::Profile(env.fam.profile("lucia"));
    assert!(!env.blobs.exists(owner, &sha), "original route archive still exists");
    let kept: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&env.db.pool)
        .await?;
    let kept = String::from_utf8(env.blobs.get_bytes(owner, &kept)?)?;
    assert!(!kept.contains("40.123456") && !kept.contains("PRIVATE_ROUTE"), "{kept}");
    let points: Vec<(String, f32, String)> = sqlx::query_as(
        "select metric, v, s.provider from wearable_sample w join wearable_source s on s.id = w.source_id \
         where document_id = $1 and t >= '2024-01-08' and t < '2024-01-10' order by t, metric",
    )
    .bind(doc)
    .fetch_all(&env.db.pool)
    .await?;
    assert_eq!(
        points,
        [
            ("hr".into(), 130.0, "strava_export".into()),
            ("distance".into(), 0.111, "strava_export".into()),
            ("active_energy".into(), 320.0, "strava_export".into()),
            ("distance".into(), 4.4, "strava_export".into()),
            ("hr".into(), 147.0, "strava_export".into()),
        ]
    );
    let (repeated, _) = upload(&env, &archive).await?;
    assert_eq!(repeated["document_id"], out["document_id"]);
    assert_eq!(repeated["accepted"], 0);
    assert_eq!(repeated["strava"], out["strava"]);
    Ok(())
}

#[tokio::test]
async fn a_later_export_restores_overlapping_readings_after_retraction() -> R {
    let env = Env::new().await?;
    let old = zip(&[
        ("activities.csv", b"Date,File\nA,activities/1.gpx\n"),
        ("activities/1.gpx", GPX),
    ])?;
    let new = zip(&[
        ("activities.csv", b"Date,File\nA,activities/1.gpx\nB,activities/2.tcx\n"),
        ("activities/1.gpx", GPX),
        ("activities/2.tcx", TCX),
    ])?;
    let (old, _) = upload(&env, &old).await?;
    let (new, _) = upload(&env, &new).await?;
    assert_eq!(new["reasons"]["duplicate"], 2);
    let old_doc: Uuid = old["document_id"].as_str().expect("old document").parse()?;
    let new_doc: Uuid = new["document_id"].as_str().expect("new document").parse()?;
    let mut tx = env.db.pool.begin().await?;
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut tx, old_doc, "test").await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(old_doc)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    jobs::drain(&env.ctx, "core", 5, None).await?;
    let docs: Vec<(Uuid, i64)> =
        sqlx::query_as("select document_id, count(*) from wearable_sample group by document_id")
            .fetch_all(&env.db.pool)
            .await?;
    assert_eq!(docs, [(new_doc, 5)]);
    Ok(())
}

#[tokio::test]
async fn an_inbox_drops_the_raw_strava_archive_and_links_a_second_arrival() -> R {
    use ownhealth_core::arrive::{Arrival, Arrived, arrive};
    use serde_json::json;

    let env = Env::new().await?;
    let archive = zip(&[
        ("activities.csv", b"File\nactivities/1.gpx\n"),
        ("activities/1.gpx", GPX),
    ])?;
    let profile = env.fam.profile("lucia");
    let owner = BlobOwner::Profile(profile);
    let inbox = env.source("folder", Some("lucia"), json!({}), None).await?;
    let sha = env.blobs.put_bytes(owner, &archive)?;
    let arrival = Arrival {
        source_id: Some(inbox.id),
        external_id: Some("first"),
        filename: Some("history.zip"),
        ..Arrival::new(env.fam.household_id, profile, "folder", &sha, archive.len() as i64)
    };
    let mut tx = env.db.pool.begin().await?;
    ownhealth_core::arrive::lock_arrival(&mut tx, env.fam.profile("lucia"), Some("strava")).await?;
    assert!(matches!(
        arrive(&mut tx, &env.blobs, &arrival).await?,
        Arrived::Queued {
            kind: "strava_zip",
            job_id: Some(_),
            ..
        }
    ));
    tx.commit().await?;
    jobs::drain(&env.ctx, "core", 5, None).await?;
    assert!(!env.blobs.exists(owner, &sha));
    let document_id = sqlx::query_scalar("select document_id from source_item where source_id = $1")
        .bind(inbox.id)
        .fetch_one(&env.db.pool)
        .await?;
    let second = Arrival {
        external_id: Some("second"),
        ..arrival
    };
    for expected in [
        Arrived::Duplicate { document_id },
        Arrived::AlreadySeen {
            document_id: Some(document_id),
        },
    ] {
        env.blobs.put_bytes(owner, &archive)?;
        let mut tx = env.db.pool.begin().await?;
        ownhealth_core::arrive::lock_arrival(&mut tx, env.fam.profile("lucia"), Some("strava")).await?;
        assert_eq!(arrive(&mut tx, &env.blobs, &second).await?, expected);
        tx.commit().await?;
        jobs::drain(&env.ctx, "core", 5, None).await?; // the queued removal of the copy runs
        assert!(!env.blobs.exists(owner, &sha));
    }
    Ok(())
}

fn inbox_arrival<'a>(
    env: &Env,
    source: Uuid,
    external_id: &'a str,
    sha: &'a str,
    size: usize,
) -> ownhealth_core::arrive::Arrival<'a> {
    let profile = env.fam.profile("lucia");
    ownhealth_core::arrive::Arrival {
        source_id: Some(source),
        external_id: Some(external_id),
        filename: Some("history.zip"),
        ..ownhealth_core::arrive::Arrival::new(env.fam.household_id, profile, "folder", sha, size as i64)
    }
}

/// A refused export gives up the inbox's hold on its raw archive, so the routes in it go too.
#[tokio::test]
async fn an_inbox_releases_a_refused_strava_archive() -> R {
    use ownhealth_core::arrive::{Arrived, arrive};

    let env = Env::new().await?;
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer.add_symlink("activities.csv", "../profile.csv", SimpleFileOptions::default())?;
    writer.start_file("activities/1.gpx", SimpleFileOptions::default())?;
    writer.write_all(GPX)?;
    let archive = writer.finish()?.into_inner();
    let owner = BlobOwner::Profile(env.fam.profile("lucia"));
    let inbox = env.source("folder", Some("lucia"), serde_json::json!({}), None).await?;
    let sha = env.blobs.put_bytes(owner, &archive)?;
    let mut tx = env.db.pool.begin().await?;
    ownhealth_core::arrive::lock_arrival(&mut tx, env.fam.profile("lucia"), Some("strava")).await?;
    let job = match arrive(
        &mut tx,
        &env.blobs,
        &inbox_arrival(&env, inbox.id, "refused", &sha, archive.len()),
    )
    .await?
    {
        Arrived::Queued {
            kind: "strava_zip",
            job_id: Some(job),
            ..
        } => job,
        other => anyhow::bail!("not queued as a Strava export: {other:?}"),
    };
    tx.commit().await?;
    jobs::drain(&env.ctx, "core", 5, None).await?;
    let (state, error): (String, Option<String>) = sqlx::query_as("select state, last_error from job where id = $1")
        .bind(job)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(state, "dead");
    assert!(error.is_some_and(|e| e.contains("strava_zip_unreadable")));
    let released: bool = sqlx::query_scalar("select raw_released_at is not null from source_item where source_id = $1")
        .bind(inbox.id)
        .fetch_one(&env.db.pool)
        .await?;
    assert!(released, "the inbox item still holds the refused archive");
    assert!(!env.blobs.exists(owner, &sha), "the refused archive still exists");
    Ok(())
}

/// An item seen before never waits for the profile's Strava export lock: it queues the removal of its
/// new copy, and the removal job reads every holder (a live import's job included) under its removal
/// claim, so it needs no export lock either.
#[tokio::test]
async fn an_already_seen_strava_arrival_queues_its_removal_without_the_export_lock() -> R {
    use ownhealth_core::arrive::{Arrived, arrive};
    use ownhealth_core::blobs::REMOVE_UPLOAD_JOB;
    use ownhealth_ingest_structured::retract::lock_exports;
    use std::time::Duration;

    let env = Env::new().await?;
    let archive = zip(&[
        ("activities.csv", b"File\nactivities/1.gpx\n"),
        ("activities/1.gpx", GPX),
    ])?;
    let profile = env.fam.profile("lucia");
    let owner = BlobOwner::Profile(profile);
    let inbox = env.source("folder", Some("lucia"), serde_json::json!({}), None).await?;
    let sha = env.blobs.put_bytes(owner, &archive)?;
    let arrival = inbox_arrival(&env, inbox.id, "first", &sha, archive.len());
    let mut tx = env.db.pool.begin().await?;
    ownhealth_core::arrive::lock_arrival(&mut tx, env.fam.profile("lucia"), Some("strava")).await?;
    arrive(&mut tx, &env.blobs, &arrival).await?;
    tx.commit().await?;
    jobs::drain(&env.ctx, "core", 5, None).await?;
    let document_id = sqlx::query_scalar("select document_id from source_item where source_id = $1")
        .bind(inbox.id)
        .fetch_one(&env.db.pool)
        .await?;

    env.blobs.put_bytes(owner, &archive)?;
    let mut barrier = env.db.pool.begin().await?;
    lock_exports(&mut barrier, profile, "strava").await?;
    let again = async {
        let mut tx = env.db.pool.begin().await?;
        ownhealth_core::arrive::lock_arrival_unless_seen(&mut tx, profile, inbox.id, "first", Some("strava")).await?;
        let arrived = arrive(&mut tx, &env.blobs, &arrival).await?;
        tx.commit().await?;
        anyhow::Ok(arrived)
    };
    let Ok(again) = tokio::time::timeout(Duration::from_secs(10), again).await else {
        anyhow::bail!("the arrival waited for the Strava export lock");
    };
    assert_eq!(
        again?,
        Arrived::AlreadySeen {
            document_id: Some(document_id)
        }
    );
    let queued: i64 =
        sqlx::query_scalar("select count(*) from job where kind = $1 and payload->>'blob' = $2 and state = 'queued'")
            .bind(REMOVE_UPLOAD_JOB)
            .bind(&sha)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(queued, 1, "the arrival queued no removal of its copy");
    let Ok(ran) = tokio::time::timeout(Duration::from_secs(10), jobs::drain(&env.ctx, "core", 5, None)).await else {
        anyhow::bail!("the removal job waited for the Strava export lock");
    };
    ran?;
    assert!(!env.blobs.exists(owner, &sha), "the queued removal left the copy");
    barrier.rollback().await?;
    Ok(())
}

/// An export of manual activities only holds the CSV and an empty activities folder. It is still a
/// Strava export: nothing imports, and every row is counted as a row without a file.
#[tokio::test]
async fn an_export_without_activity_files_counts_its_rows() -> R {
    let env = Env::new().await?;
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer.start_file("activities.csv", SimpleFileOptions::default())?;
    writer.write_all(b"Activity ID,Activity Name,Filename\n1,Manual walk,\n2,Manual run,\n")?;
    writer.add_directory("activities/", SimpleFileOptions::default())?;
    writer.start_file("profile.csv", SimpleFileOptions::default())?;
    writer.write_all(b"Athlete ID\n1\n")?;
    let archive = writer.finish()?.into_inner();
    let (out, _) = upload(&env, &archive).await?;
    assert_eq!(out["accepted"], 0, "{out}");
    assert_eq!(out["strava"]["files_imported"], 0);
    assert_eq!(out["strava"]["rows_without_file"], 2);
    assert_eq!(out["strava"]["files_without_row"], 0);
    Ok(())
}

/// Removal jobs never hold a worker while a backup copies the files: each answers at once that it runs
/// again after the copy, without spending an attempt, and the jobs queued after them run meanwhile.
#[tokio::test]
async fn removal_jobs_hold_no_worker_while_a_backup_copies() -> R {
    use ownhealth_core::blobs::{REMOVE_UPLOAD_JOB, end_copy, hold_for_copy};
    use std::time::Duration;

    let env = Env::new().await?;
    jobs::register_handler("test.after_removals", |_, _| Box::pin(async { Ok(None) }));
    let mut copies = Vec::new();
    for (who, body) in [
        ("lucia", &b"first synthetic upload"[..]),
        ("alex", &b"second synthetic upload"[..]),
    ] {
        let owner = BlobOwner::Profile(env.fam.profile(who));
        let sha = env.blobs.put_bytes(owner, body)?;
        sqlx::query(
            "insert into job (kind, payload) values ($1, jsonb_build_object('household_id', $2::text, \
             'profile_id', $3::text, 'blob', $4::text))",
        )
        .bind(REMOVE_UPLOAD_JOB)
        .bind(env.fam.household_id.to_string())
        .bind(env.fam.profile(who).to_string())
        .bind(&sha)
        .execute(&env.db.pool)
        .await?;
        copies.push((owner, sha));
    }
    let other: i64 =
        sqlx::query_scalar("insert into job (kind, payload) values ('test.after_removals', '{}') returning id")
            .fetch_one(&env.db.pool)
            .await?;
    let mut backup = env.db.pool.acquire().await?;
    hold_for_copy(&mut backup).await?;
    let ran = tokio::time::timeout(Duration::from_secs(10), jobs::drain(&env.ctx, "core", 10, None)).await;
    let Ok(ran) = ran else {
        end_copy(&mut backup).await?;
        anyhow::bail!("a removal job waited for the backup and held the worker");
    };
    ran?;
    let state: String = sqlx::query_scalar("select state from job where id = $1")
        .bind(other)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(state, "done", "the job queued after the removals did not run");
    let waiting: Vec<(String, i32, bool)> = sqlx::query_as(
        "select state, attempts, run_after > now() + interval '30 minutes' from job where kind = $1 order by id",
    )
    .bind(REMOVE_UPLOAD_JOB)
    .fetch_all(&env.db.pool)
    .await?;
    assert_eq!(waiting, vec![("queued".to_string(), 0, true); 2], "{waiting:?}");
    for (owner, sha) in &copies {
        assert!(env.blobs.exists(*owner, sha), "a copy went while the backup copied");
    }
    end_copy(&mut backup).await?;
    sqlx::query("update job set run_after = now() where kind = $1")
        .bind(REMOVE_UPLOAD_JOB)
        .execute(&env.db.pool)
        .await?;
    jobs::drain(&env.ctx, "core", 10, None).await?;
    for (owner, sha) in &copies {
        assert!(
            !env.blobs.exists(*owner, sha),
            "a removal left its copy after the backup"
        );
    }
    Ok(())
}

/// An item seen before removes its new copy without waiting for a backup: the arrival holds the
/// profile row and its export key, which a wait would keep from a profile deletion for the whole copy.
/// While a backup copies, the removal is queued; the job waits for the copy in a transaction of its own
/// and removes the file once no row holds it.
#[tokio::test]
async fn an_already_seen_arrival_queues_its_removal_while_a_backup_copies() -> R {
    use ownhealth_core::arrive::{Arrived, arrive};
    use ownhealth_core::blobs::{REMOVE_UPLOAD_JOB, end_copy, hold_for_copy};
    use std::time::Duration;

    let env = Env::new().await?;
    let archive = zip(&[
        ("activities.csv", b"File\nactivities/1.gpx\n"),
        ("activities/1.gpx", GPX),
    ])?;
    let owner = BlobOwner::Profile(env.fam.profile("lucia"));
    let inbox = env.source("folder", Some("lucia"), serde_json::json!({}), None).await?;
    let sha = env.blobs.put_bytes(owner, &archive)?;
    let arrival = inbox_arrival(&env, inbox.id, "first", &sha, archive.len());
    let mut tx = env.db.pool.begin().await?;
    ownhealth_core::arrive::lock_arrival(&mut tx, env.fam.profile("lucia"), Some("strava")).await?;
    arrive(&mut tx, &env.blobs, &arrival).await?;
    tx.commit().await?;
    jobs::drain(&env.ctx, "core", 5, None).await?;

    env.blobs.put_bytes(owner, &archive)?;
    let mut backup = env.db.pool.acquire().await?;
    hold_for_copy(&mut backup).await?;
    let mut tx = env.db.pool.begin().await?;
    ownhealth_core::arrive::lock_arrival(&mut tx, env.fam.profile("lucia"), Some("strava")).await?;
    let arrived = tokio::time::timeout(Duration::from_secs(10), arrive(&mut tx, &env.blobs, &arrival)).await;
    let arrived = match arrived {
        Ok(arrived) => arrived?,
        Err(_) => {
            end_copy(&mut backup).await?;
            drop(tx);
            anyhow::bail!("the arrival waited for the backup while it held its profile and export locks");
        }
    };
    assert!(matches!(arrived, Arrived::AlreadySeen { .. }), "{arrived:?}");
    tx.commit().await?;
    // the same item again while the copy runs: one removal waits in the queue
    let mut tx = env.db.pool.begin().await?;
    ownhealth_core::arrive::lock_arrival(&mut tx, env.fam.profile("lucia"), Some("strava")).await?;
    let again = arrive(&mut tx, &env.blobs, &arrival).await?;
    assert!(matches!(again, Arrived::AlreadySeen { .. }), "{again:?}");
    tx.commit().await?;
    assert!(env.blobs.exists(owner, &sha), "the copy went while the backup copied");
    let queued: i64 =
        sqlx::query_scalar("select count(*) from job where kind = $1 and payload->>'blob' = $2 and state = 'queued'")
            .bind(REMOVE_UPLOAD_JOB)
            .bind(&sha)
            .fetch_one(&env.db.pool)
            .await?;
    assert_eq!(queued, 1, "one removal per file and profile waits in the queue");
    end_copy(&mut backup).await?;
    jobs::drain(&env.ctx, "core", 5, None).await?;
    assert!(!env.blobs.exists(owner, &sha), "the queued removal left the copy");
    Ok(())
}

/// A queued removal never holds a worker while a backup copies the files: it answers at once and runs
/// again after the copy, without spending an attempt. Its result says whether a copy went: none does
/// while a live job still names the bytes.
#[tokio::test]
async fn a_queued_removal_runs_again_after_a_backup_instead_of_waiting_for_it() -> R {
    use ownhealth_core::blobs::{REMOVE_UPLOAD_JOB, end_copy, hold_for_copy};
    use std::time::Duration;

    let env = Env::new().await?;
    ownhealth_auth::household::register();
    let profile = env.fam.profile("lucia");
    let owner = BlobOwner::Profile(profile);
    let gone = env.blobs.put_bytes(owner, b"a duplicate arrival's copy")?;
    let kept = env.blobs.put_bytes(owner, b"the copy a queued import still names")?;
    // a live import of the second file, in a queue this test does not run
    sqlx::query(
        "insert into job (queue, kind, payload) values ('ocr', 'import.strava_zip', \
         jsonb_build_object('profile_id', $1::text, 'blob_sha256', $2::text))",
    )
    .bind(profile.to_string())
    .bind(&kept)
    .execute(&env.db.pool)
    .await?;
    let mut ids = Vec::new();
    for sha in [&gone, &kept] {
        let mut conn = env.db.pool.acquire().await?;
        let payload = serde_json::json!({"household_id": env.fam.household_id, "profile_id": profile, "blob": sha});
        let id = jobs::enqueue(&mut conn, REMOVE_UPLOAD_JOB, &payload, jobs::EnqueueOptions::default()).await?;
        ids.push(id.ok_or_else(|| anyhow::anyhow!("the removal was not queued"))?);
    }
    let mut backup = env.db.pool.acquire().await?;
    hold_for_copy(&mut backup).await?;
    let ran = tokio::time::timeout(Duration::from_secs(10), jobs::drain(&env.ctx, "core", 5, None)).await;
    if ran.is_err() {
        end_copy(&mut backup).await?;
        anyhow::bail!("a removal job held its worker while the backup copied the files");
    }
    ran??;
    let waiting: Vec<(String, i32, bool)> = sqlx::query_as(
        "select state, attempts, run_after > now() + interval '30 minutes' from job where id = any($1) order by id",
    )
    .bind(&ids)
    .fetch_all(&env.db.pool)
    .await?;
    assert_eq!(
        waiting,
        [("queued".to_string(), 0, true), ("queued".to_string(), 0, true)],
        "the removals spent an attempt, or run again before the copy can be over"
    );
    assert!(env.blobs.exists(owner, &gone), "a copy went while the backup copied");
    end_copy(&mut backup).await?;
    sqlx::query("update job set run_after = now() where id = any($1)")
        .bind(&ids)
        .execute(&env.db.pool)
        .await?;
    jobs::drain(&env.ctx, "core", 5, None).await?;
    let results: Vec<(String, Option<Value>)> =
        sqlx::query_as("select state, result from job where id = any($1) order by id")
            .bind(&ids)
            .fetch_all(&env.db.pool)
            .await?;
    assert_eq!(
        results,
        [
            ("done".to_string(), Some(serde_json::json!({"removed": true}))),
            ("done".to_string(), Some(serde_json::json!({"removed": false}))),
        ]
    );
    assert!(
        !env.blobs.exists(owner, &gone),
        "the removal left the copy nobody holds"
    );
    assert!(
        env.blobs.exists(owner, &kept),
        "the removal took the copy a queued import names"
    );
    Ok(())
}

/// The worker stops on the last attempt after the commit that saved the readings, or fails there: the job is
/// done, nobody is told that the import failed, and the ZIP goes. An export without readings is as complete.
/// Progress alone still ends dead.
#[tokio::test]
async fn a_last_attempt_that_saved_a_strava_export_ends_done_and_lets_go_of_the_zip() -> R {
    let rows = b"Activity ID,Activity Name,Filename\n3,Run,activities/3.gpx\n";
    let full = zip(&[("activities.csv", rows), ("activities/3.gpx", GPX)])?;
    let empty = zip(&[
        (
            "activities.csv",
            b"Activity ID,Activity Name,Filename\n1,Manual walk,\n",
        ),
        ("activities/9.gpx", b"not GPX"),
    ])?;
    for (what, archive, saved, expired) in [
        ("readings", &full, true, true),
        ("readings", &full, true, false),
        ("no readings", &empty, true, true),
        ("readings", &full, false, true),
        ("readings", &full, false, false),
    ] {
        let case = format!("{what}, saved {saved}, expired {expired}");
        let env = Env::new().await?;
        let end = stop_on_the_last_attempt(&env, "strava", archive, saved, expired).await?;
        let expected = if saved { ("done", 0) } else { ("dead", 1) };
        assert_eq!((end.state.as_str(), end.told), expected, "{case}: {:?}", end.error);
        assert_eq!(end.error.is_none(), saved, "{case}");
        assert!(!end.zip_left, "{case}: the ZIP is still there");
    }
    Ok(())
}
