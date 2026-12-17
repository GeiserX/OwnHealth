//! Slice 41: `POST /api/imaging/import` keeps a hospital CD, as a zip or as a folder of up to 20,000
//! files, as one zip of the profile before anything reads it, and queues its import. `/api/imports`
//! keeps its 1,000-part cap.

mod lane_i;

use std::convert::Infallible;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

use axum::body::{Body, Bytes};
use futures::{StreamExt, stream};
use http::{Request, StatusCode, header};
use lane_i::{App, R, app, item};
use ownhealth_core::Runtime;
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::orthanc::OrthancConfig;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// The app with imaging on (an Orthanc nobody calls: the route only stores and queues).
async fn imaging_app() -> anyhow::Result<App> {
    let mut a = app().await?;
    let mut settings = (*a.rt.settings).clone();
    settings.orthanc = Some(OrthancConfig {
        url: "http://127.0.0.1:9".into(),
        user: "ownhealth".into(),
        password: ownhealth_core::ids::token_hex(16),
    });
    a.rt = Runtime::with_pool(settings, a.db.pool.clone())?;
    Ok(a)
}

/// A multipart form: text fields, then `files` parts (name as the browser sends it, bytes).
fn form(fields: &[(&str, &str)], files: &[(String, Vec<u8>)]) -> (String, Vec<u8>) {
    let boundary = "ownhealth-imaging-boundary";
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
        );
    }
    for (name, bytes) in files {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"{name}\"\r\n\
                 Content-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

async fn post(
    a: &App,
    who: &str,
    uri: &str,
    fields: &[(&str, &str)],
    files: &[(String, Vec<u8>)],
) -> anyhow::Result<(StatusCode, Value)> {
    let (ctype, body) = form(fields, files);
    let req = Request::post(uri)
        .header(header::COOKIE, a.cookie(who).await?)
        .header(header::CONTENT_TYPE, ctype)
        .body(Body::from(body))?;
    a.send(req).await
}

fn zip_of(files: &[(&str, &[u8])]) -> anyhow::Result<Vec<u8>> {
    let mut out = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(&mut out);
    for (name, bytes) in files {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())?;
        zip.write_all(bytes)?;
    }
    zip.finish()?;
    Ok(out.into_inner())
}

/// What `files` should be: synthetic bytes, the route reads none of them.
fn disc() -> Vec<(String, Vec<u8>)> {
    vec![
        ("CD/DICOMDIR".into(), b"synthetic directory".to_vec()),
        ("CD/DICOM/IM0001".into(), b"synthetic image one".to_vec()),
        ("CD/viewer.exe".into(), b"synthetic viewer".to_vec()),
    ]
}

async fn imports(a: &App, pid: Uuid) -> anyhow::Result<Vec<(Uuid, Vec<u8>, Option<String>, i64, i32)>> {
    Ok(sqlx::query_as(
        "select id, zip_blob, filename, size_bytes, files from imaging_import where profile_id = $1 order by created_at",
    )
    .bind(pid)
    .fetch_all(&a.rt.pool)
    .await?)
}

#[tokio::test]
async fn a_zip_is_kept_as_one_blob_of_the_profile_and_its_import_is_queued() -> R {
    let a = imaging_app().await?;
    let alex = a.family.profile("alex");
    let zip = zip_of(&[
        ("DICOM/IM1", b"one"),
        ("DICOM/IM2", b"two"),
        ("autorun.inf", b"[autorun]"),
    ])?;
    let (s, v) = post(
        &a,
        "alex",
        "/imaging/import",
        &[("profile", "alex")],
        &[("cd.zip".into(), zip.clone())],
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["duplicate"], json!(false));
    assert_eq!(v["files"], json!(3));
    let job = v["job_id"].as_i64().ok_or_else(|| anyhow::anyhow!("no job: {v}"))?;
    let rows = imports(&a, alex).await?;
    assert_eq!(rows.len(), 1);
    let (id, sha, filename, size, files) = rows[0].clone();
    assert_eq!(v["import_id"], json!(id));
    assert_eq!(sha, Sha256::digest(&zip).to_vec(), "the zip is kept as it came");
    assert_eq!(filename.as_deref(), Some("cd.zip"));
    assert_eq!(size, i64::try_from(zip.len())?);
    assert_eq!(files, 3);
    assert_eq!(a.rt.blobs.get_bytes(BlobOwner::Profile(alex), &hex(&sha))?, zip);
    // the import job, as /api/jobs lists it
    let (s, jobs) = a.get("alex", &format!("/jobs?ids={job}")).await?;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(jobs["jobs"][0]["kind"], "import.dicom");
    assert_eq!(jobs["jobs"][0]["filename"], "cd.zip");
    assert_eq!(jobs["jobs"][0]["profile_id"], json!(alex));
    let audited = a
        .count(&format!(
            "select count(*) from audit_event where action = 'imaging.import' and profile_id = '{alex}' \
             and resource_ids = array['{id}']"
        ))
        .await?;
    assert_eq!(audited, 1);
    // the spooled copies are gone
    let left: Vec<_> = std::fs::read_dir(a.rt.settings.blobs_path().join("tmp"))?.collect();
    assert!(left.is_empty(), "{left:?}");
    // the same zip again is the same import
    let (s, again) = post(
        &a,
        "alex",
        "/imaging/import",
        &[("profile", "alex")],
        &[("copy.zip".into(), zip)],
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{again}");
    assert_eq!(again["duplicate"], json!(true));
    assert_eq!(again["import_id"], v["import_id"]);
    assert_eq!(imports(&a, alex).await?.len(), 1);
    Ok(())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[tokio::test]
async fn a_folder_becomes_one_zip_of_its_files() -> R {
    let a = imaging_app().await?;
    let alex = a.family.profile("alex");
    let (s, v) = post(&a, "alex", "/imaging/import", &[("profile", "alex")], &disc()).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["files"], json!(3));
    let rows = imports(&a, alex).await?;
    assert_eq!(rows[0].2.as_deref(), Some("CD.zip"));
    let zip = a.rt.blobs.get_bytes(BlobOwner::Profile(alex), &hex(&rows[0].1))?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip))?;
    let names: Vec<String> = archive
        .file_names()
        .filter_map(|n| n.ok())
        .map(|n| n.to_string())
        .collect();
    assert_eq!(names, ["CD/DICOMDIR", "CD/DICOM/IM0001", "CD/viewer.exe"]);
    let mut image = Vec::new();
    archive.by_name("CD/DICOM/IM0001")?.read_to_end(&mut image)?;
    assert_eq!(image, b"synthetic image one");
    Ok(())
}

#[tokio::test]
async fn a_folder_holds_at_most_20000_files() -> R {
    let a = imaging_app().await?;
    let files: Vec<(String, Vec<u8>)> = (0..20_001)
        .map(|i| (format!("CD/DICOM/IM{i:05}"), vec![b'x']))
        .collect();
    let (s, v) = post(&a, "alex", "/imaging/import", &[("profile", "alex")], &files).await?;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
    assert_eq!(v["detail"]["code"], "too_many_files", "{v}");
    assert!(imports(&a, a.family.profile("alex")).await?.is_empty());
    let left: Vec<_> = std::fs::read_dir(a.rt.settings.blobs_path().join("tmp"))?.collect();
    assert!(left.is_empty(), "{} spooled files left", left.len());
    Ok(())
}

#[tokio::test]
async fn the_general_upload_keeps_its_1000_part_cap() -> R {
    let a = imaging_app().await?;
    let files: Vec<(String, Vec<u8>)> = (0..1001).map(|i| (format!("p{i}.pdf"), b"%PDF-1.4".to_vec())).collect();
    let (s, v) = post(&a, "alex", "/imports", &[("profile", "alex")], &files).await?;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    Ok(())
}

#[tokio::test]
async fn a_zip_that_does_not_open_is_refused() -> R {
    let a = imaging_app().await?;
    let mut zip = zip_of(&[("DICOM/IM1", b"one")])?;
    zip.truncate(zip.len() - 10);
    let (s, v) = post(
        &a,
        "alex",
        "/imaging/import",
        &[("profile", "alex")],
        &[("cd.zip".into(), zip)],
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["detail"]["code"], "invalid_zip", "{v}");
    assert!(imports(&a, a.family.profile("alex")).await?.is_empty());
    Ok(())
}

async fn a_refused_upload_does_not_read_the_file(who: &str, profile_first: bool, expected: StatusCode) -> R {
    let a = imaging_app().await?;
    let boundary = "ownhealth-imaging-test";
    let profile = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"profile\"\r\n\r\nalex\r\n");
    let file_header =
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"CD/IM1\"\r\n\r\n");
    let mut prefix = String::new();
    if profile_first {
        prefix.push_str(&profile);
    }
    prefix.push_str(&file_header);
    let suffix = format!(
        "synthetic image\r\n{}--{boundary}--\r\n",
        if profile_first { "" } else { &profile }
    );

    let read_file = Arc::new(AtomicBool::new(false));
    let read_file_in_stream = Arc::clone(&read_file);
    let staging = a.rt.settings.blobs_path().join("tmp");
    let staged_for_stream = staging.clone();
    let mut suffix = Some(Bytes::from(suffix));
    // Multer can buffer ready chunks while it reads the headers. Make the file available once
    // the route opens a spool, as if the client is still sending the file.
    let file = stream::poll_fn(move |_| {
        if suffix.is_none() {
            return Poll::Ready(None);
        }
        if !std::fs::read_dir(&staged_for_stream).is_ok_and(|mut entries| entries.next().is_some()) {
            return Poll::Pending;
        }
        read_file_in_stream.store(true, Ordering::Relaxed);
        Poll::Ready(suffix.take().map(Ok::<_, Infallible>))
    });
    let body = stream::iter([Ok(Bytes::from(prefix))]).chain(file);
    let req = Request::post("/imaging/import")
        .header(header::COOKIE, a.cookie(who).await?)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from_stream(body))?;
    let (status, response) = tokio::time::timeout(Duration::from_secs(10), a.send(req)).await??;
    assert_eq!(status, expected, "{response}");
    assert!(
        !read_file.load(Ordering::Relaxed),
        "the upload opened a spool and read the file"
    );
    assert!(std::fs::read_dir(staging)?.next().is_none());
    assert_eq!(a.count("select count(*) from imaging_import").await?, 0);
    Ok(())
}

#[tokio::test]
async fn files_before_profile_are_refused_before_the_file_body_is_read() -> R {
    a_refused_upload_does_not_read_the_file("alex", false, StatusCode::BAD_REQUEST).await
}

#[tokio::test]
async fn a_caller_without_import_is_refused_before_the_file_body_is_read() -> R {
    a_refused_upload_does_not_read_the_file("sam", true, StatusCode::FORBIDDEN).await
}

#[tokio::test]
async fn only_someone_who_may_import_on_the_profile_imports_and_only_with_imaging_on() -> R {
    let a = imaging_app().await?;
    // sam is a viewer on alex, and has no grant on carmen
    let (s, v) = post(&a, "sam", "/imaging/import", &[("profile", "alex")], &disc()).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = post(&a, "sam", "/imaging/import", &[("profile", "carmen")], &disc()).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let (s, v) = post(&a, "alex", "/imaging/import", &[("profile", "alex")], &[]).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let n = a.count("select count(*) from imaging_import").await?;
    assert_eq!(n, 0);
    // imaging off: nothing is read or kept
    let off = app().await?;
    let (s, v) = post(&off, "alex", "/imaging/import", &[("profile", "alex")], &disc()).await?;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["detail"]["code"], "imaging_off", "{v}");
    Ok(())
}

/// Narrows `who`'s grant on `profile` to these categories.
async fn narrow(a: &App, who: &str, profile: &str, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user(who))
        .bind(a.family.profile(profile))
        .bind(categories.iter().map(|c| c.to_string()).collect::<Vec<_>>())
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_held_study_shows_in_review_only_to_those_who_may_read_records() -> R {
    let a = imaging_app().await?;
    let payload = json!({"import_id": Uuid::new_v4(), "study_uid": "1.2.826.0.1.3680043.10.999.41.5",
        "reason": "identity_mismatch", "patient_name": "ORTEGA CARMEN", "patient_birth_date": "1955-01-30",
        "modality": "MR", "study_date": "2026-09-14", "description": "RM CEREBRO", "series": 2,
        "instances": 9, "filename": "cd.zip"});
    let id = item(&a, "carmen", "imaging_study", Some(payload), json!({})).await?;
    // alex is carmen's caregiver: with read:records he reviews the study
    let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert!(listed.to_string().contains(&id.to_string()), "{listed}");
    // without it, the item is withheld like the study itself
    narrow(&a, "alex", "carmen", &["read:summary", "read:labs"]).await?;
    let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert!(!listed.to_string().contains(&id.to_string()), "{listed}");
    assert!(!listed.to_string().contains("ORTEGA"), "{listed}");
    let (s, one) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{one}");
    let (s, v) = a.post("alex", &format!("/review/{id}/accept"), Some(json!({}))).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let (s, v) = a.post("alex", &format!("/review/{id}/dismiss"), None).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    Ok(())
}

#[tokio::test]
async fn only_visible_held_studies_count_in_review_and_the_badge() -> R {
    let a = imaging_app().await?;
    item(&a, "carmen", "imaging_study", Some(json!({})), json!({})).await?;
    item(&a, "alex", "imaging_study", Some(json!({})), json!({})).await?;
    item(&a, "carmen", "candidate_row", None, json!({})).await?;
    narrow(&a, "alex", "carmen", &["read:summary", "read:labs"]).await?;

    let (status, listed) = a.get("alex", "/review").await?;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let (status, me) = a.get("alex", "/me").await?;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(listed["items"].as_array().map(Vec::len), Some(2), "{listed}");
    assert_eq!((&listed["open"], &me["review_open"]), (&json!(2), &json!(2)));

    for uri in ["/review?profile=carmen", "/review?profile=alex"] {
        let (status, listed) = a.get("alex", uri).await?;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed["items"].as_array().map(Vec::len), Some(1), "{listed}");
        assert_eq!(listed["open"], json!(1), "{listed}");
    }
    Ok(())
}

#[tokio::test]
async fn a_zip_of_more_files_than_the_import_reads_is_refused_before_it_is_kept() -> R {
    let a = imaging_app().await?;
    let mut out = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut out);
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for i in 0..=ownhealth_imaging::import::MAX_ENTRIES {
            zip.start_file(format!("{i}"), opts)?;
        }
        zip.finish()?;
    }
    let (s, v) = post(
        &a,
        "alex",
        "/imaging/import",
        &[("profile", "alex")],
        &[("big.zip".into(), out.into_inner())],
    )
    .await?;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
    assert_eq!(v["detail"]["code"], "too_many_files", "{v}");
    assert!(imports(&a, a.family.profile("alex")).await?.is_empty());
    assert_eq!(
        a.count("select count(*) from job where kind = 'import.dicom'").await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn a_dicom_import_job_shows_its_file_name_and_counts_only_to_those_who_may_read_records() -> R {
    let a = imaging_app().await?;
    let (s, v) = post(&a, "alex", "/imaging/import", &[("profile", "alex")], &disc()).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let job = v["job_id"].as_i64().ok_or_else(|| anyhow::anyhow!("no job: {v}"))?;
    sqlx::query(
        "update job set result = '{\"imported\": 1}'::jsonb, last_error = 'Synthetic study failed' where id = $1",
    )
    .bind(job)
    .execute(&a.rt.pool)
    .await?;
    // sam views alex's labs only
    narrow(&a, "sam", "alex", &["read:summary", "read:labs"]).await?;
    let (s, jobs) = a.get("sam", &format!("/jobs?ids={job}")).await?;
    assert_eq!(s, StatusCode::OK, "{jobs}");
    let seen = &jobs["jobs"][0];
    assert_eq!(seen["kind"], "import.dicom", "{jobs}");
    assert_eq!(seen["filename"], Value::Null, "{jobs}");
    assert_eq!(seen["result"], Value::Null, "{jobs}");
    assert_eq!(seen.get("last_error"), Some(&Value::Null), "{jobs}");
    // Alex reads records: he sees all three fields.
    let (_, jobs) = a.get("alex", &format!("/jobs?ids={job}")).await?;
    assert_eq!(jobs["jobs"][0]["filename"], "CD.zip", "{jobs}");
    assert_eq!(jobs["jobs"][0]["result"]["imported"], 1, "{jobs}");
    assert_eq!(jobs["jobs"][0]["last_error"], "Synthetic study failed", "{jobs}");
    Ok(())
}

#[tokio::test]
async fn round8_reading_dicom_job_details_writes_one_request_audit() -> R {
    let a = imaging_app().await?;
    let (status, v) = post(&a, "alex", "/imaging/import", &[("profile", "alex")], &disc()).await?;
    assert_eq!(status, StatusCode::OK, "{v}");
    let job = v["job_id"].as_i64().ok_or_else(|| anyhow::anyhow!("no job: {v}"))?;
    let second: i64 =
        sqlx::query_scalar("insert into job (kind, payload) select kind, payload from job where id = $1 returning id")
            .bind(job)
            .fetch_one(&a.rt.pool)
            .await?;
    let path = format!("/jobs?ids={job},{second}");
    narrow(&a, "sam", "alex", &["read:summary"]).await?;
    let (status, body) = a.get("sam", &path).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["jobs"].as_array().map(Vec::len), Some(2));
    let (status, body) = a.get("alex", &path).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["jobs"][0]["filename"], "CD.zip", "{body}");
    let audits: Vec<(Uuid, Option<Uuid>, Vec<String>)> = sqlx::query_as(
        "select actor_id, profile_id, resource_ids from audit_event where tool = 'GET /api/jobs' and action = 'read'",
    )
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(
        audits,
        [(
            a.family.user("alex"),
            Some(a.family.profile("alex")),
            vec![second.to_string(), job.to_string()],
        )]
    );
    Ok(())
}

#[tokio::test]
async fn a_single_file_upload_is_named_after_the_file() -> R {
    let a = imaging_app().await?;
    let (s, v) = post(
        &a,
        "alex",
        "/imaging/import",
        &[("profile", "alex")],
        &[("IM0001".into(), b"synthetic image".to_vec())],
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let rows = imports(&a, a.family.profile("alex")).await?;
    assert_eq!(rows[0].2.as_deref(), Some("IM0001"));
    Ok(())
}

#[tokio::test]
async fn a_damaged_zip_name_selects_zip_validation() -> R {
    let a = imaging_app().await?;
    let mut zip = zip_of(&[("DICOM/IM1", b"one")])?;
    zip[0] ^= 0xff;
    let (status, body) = post(
        &a,
        "alex",
        "/imaging/import",
        &[("profile", "alex")],
        &[("CD.ZIP".into(), zip)],
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"]["code"], "invalid_zip");
    Ok(())
}

#[tokio::test]
async fn a_zip_mime_type_selects_zip_validation_without_a_zip_name() -> R {
    let a = imaging_app().await?;
    let (mime, mut body) = form(&[("profile", "alex")], &[("disc".into(), b"damaged archive".to_vec())]);
    let binary = b"application/octet-stream";
    let start = body
        .windows(binary.len())
        .position(|w| w == binary)
        .ok_or_else(|| anyhow::anyhow!("missing multipart content type"))?;
    body.splice(
        start..start + binary.len(),
        b"application/zip; charset=binary".iter().copied(),
    );
    let req = Request::post("/imaging/import")
        .header(header::COOKIE, a.cookie("alex").await?)
        .header(header::CONTENT_TYPE, mime)
        .body(Body::from(body))?;
    let (status, body) = a.send(req).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"]["code"], "invalid_zip");
    Ok(())
}

#[tokio::test]
async fn an_empty_zip_is_stored_without_wrapping_it() -> R {
    let a = imaging_app().await?;
    let zip = zip_of(&[])?;
    let (status, body) = post(
        &a,
        "alex",
        "/imaging/import",
        &[("profile", "alex")],
        &[("disc".into(), zip.clone())],
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["files"], 0);
    let rows = imports(&a, a.family.profile("alex")).await?;
    assert_eq!(rows[0].1, Sha256::digest(&zip).to_vec());
    Ok(())
}

#[tokio::test]
async fn hidden_imaging_items_do_not_count_as_withheld() -> R {
    let a = imaging_app().await?;
    item(&a, "carmen", "imaging_study", Some(json!({})), json!({})).await?;
    narrow(&a, "alex", "carmen", &["read:summary", "read:labs"]).await?;
    let (status, body) = a.get("alex", "/review?profile=carmen&kind=imaging_study").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"items": [], "open": 0, "open_by_kind": {}}));
    Ok(())
}

#[tokio::test]
async fn hidden_imaging_items_do_not_take_up_page_slots() -> R {
    let a = imaging_app().await?;
    for _ in 0..3 {
        item(&a, "carmen", "imaging_study", Some(json!({})), json!({})).await?;
    }
    let first = item(&a, "carmen", "candidate_row", None, json!({})).await?;
    let second = item(&a, "carmen", "candidate_row", None, json!({})).await?;
    narrow(&a, "alex", "carmen", &["read:summary", "read:labs"]).await?;
    sqlx::query(
        "update review_item set created_at = case when id = $1 then '2026-01-01'::timestamptz \
         else '2026-01-02'::timestamptz end where id in ($1, $2)",
    )
    .bind(first)
    .bind(second)
    .execute(&a.rt.pool)
    .await?;
    for (offset, expected) in [(0, vec![first, second]), (1, vec![second])] {
        let (status, body) = a
            .get("alex", &format!("/review?profile=carmen&limit=2&offset={offset}"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body["items"].as_array().expect("items");
        let ids: Vec<Value> = items.iter().map(|item| item["id"].clone()).collect();
        assert_eq!(
            ids,
            expected.into_iter().map(|id| json!(id)).collect::<Vec<_>>(),
            "{body}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn round5_listing_held_studies_audits_one_read_of_the_visible_items() -> R {
    let a = imaging_app().await?;
    let id = item(&a, "carmen", "imaging_study", Some(json!({})), json!({})).await?;
    let second = item(&a, "carmen", "imaging_study", Some(json!({})), json!({})).await?;
    item(&a, "alex", "imaging_study", Some(json!({})), json!({})).await?;
    let (status, result) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["items"].as_array().map(Vec::len), Some(2));
    let rows: Vec<(Option<Uuid>, Option<Vec<String>>)> = sqlx::query_as(
        "select profile_id, resource_ids from audit_event where actor_id = $1 and tool = 'review' and action = 'read'",
    )
    .bind(a.family.user("alex"))
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, Some(a.family.profile("carmen")));
    let mut expected = vec![id.to_string(), second.to_string()];
    expected.sort();
    let mut actual = rows[0].1.clone().unwrap_or_default();
    actual.sort();
    assert_eq!(actual, expected);
    Ok(())
}

#[tokio::test]
async fn round5_reading_a_held_study_audits_only_the_authorized_item() -> R {
    let a = imaging_app().await?;
    let id = item(&a, "carmen", "imaging_study", Some(json!({})), json!({})).await?;
    let url = format!("/review/{id}");
    let (status, result) = a.get("alex", &url).await?;
    assert_eq!(status, StatusCode::OK, "{result}");
    narrow(&a, "alex", "carmen", &["read:summary", "read:labs"]).await?;
    assert_eq!(a.get("alex", &url).await?.0, StatusCode::NOT_FOUND);
    let rows: Vec<(Option<Uuid>, Option<Vec<String>>)> = sqlx::query_as(
        "select profile_id, resource_ids from audit_event where actor_id = $1 and tool = 'review' and action = 'read'",
    )
    .bind(a.family.user("alex"))
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(rows, [(Some(a.family.profile("carmen")), Some(vec![id.to_string()]))]);
    Ok(())
}

/// A study of upload `import_id` held in review on `who`'s profile, as the import files it.
async fn held_study(a: &App, who: &str, import_id: Uuid, uid: &str) -> anyhow::Result<Uuid> {
    let mut c = a.conn().await?;
    Ok(ownhealth_core::review::create_item(
        &mut c,
        &ownhealth_core::review::ReviewItemIn {
            kind: "imaging_study".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(a.family.profile(who)),
            payload: json!({"import_id": import_id, "study_uid": uid, "reason": "identity_mismatch",
                "patient_name": "ORTEGA CARMEN", "modality": "CT", "series": 1, "instances": 3}),
            reasons: vec!["identity_mismatch".into()],
            ref_table: Some("imaging_import".into()),
            ref_id: Some(import_id),
            ..Default::default()
        },
    )
    .await?)
}

/// Uploads a disc to alex's profile and lets its import end, as it does once Orthanc answered.
async fn uploaded(a: &App) -> anyhow::Result<(Uuid, String)> {
    let (s, v) = post(a, "alex", "/imaging/import", &[("profile", "alex")], &disc()).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let import_id: Uuid = serde_json::from_value(v["import_id"].clone())?;
    sqlx::query("update job set state = 'done', finished_at = now() where kind = 'import.dicom'")
        .execute(&a.rt.pool)
        .await?;
    let sha = imports(a, a.family.profile("alex")).await?[0].1.clone();
    Ok((import_id, hex(&sha)))
}

async fn delete(a: &App, who: &str, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::delete(uri)
        .header(header::COOKIE, a.cookie(who).await?)
        .body(Body::empty())?;
    a.send(req).await
}

/// Runs the queued release of a removed upload's zip.
async fn release(a: &App) -> anyhow::Result<usize> {
    ownhealth_imaging::register();
    let kinds = [ownhealth_imaging::remove::RELEASE_JOB.to_string()];
    Ok(ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?)
}

#[tokio::test]
async fn an_upload_that_went_to_the_wrong_profile_is_removed_with_its_held_studies_and_its_zip() -> R {
    let a = imaging_app().await?;
    let alex = a.family.profile("alex");
    let (s, v) = post(&a, "alex", "/imaging/import", &[("profile", "alex")], &disc()).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let import_id = v["import_id"].as_str().unwrap_or_default().to_string();
    let uri = format!("/imaging/imports/{import_id}");
    // its import has not run yet
    let (s, v) = delete(&a, "alex", &uri).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["detail"]["code"], "upload_importing", "{v}");

    sqlx::query("update job set state = 'done', finished_at = now() where kind = 'import.dicom'")
        .execute(&a.rt.pool)
        .await?;
    let import_id: Uuid = import_id.parse()?;
    let first = held_study(&a, "alex", import_id, "1.2.826.0.1.3680043.10.999.43.7").await?;
    let second = held_study(&a, "alex", import_id, "1.2.826.0.1.3680043.10.999.43.8").await?;
    let sha = hex(&imports(&a, alex).await?[0].1);
    // sam views alex's profile: he may not remove its uploads
    let (s, v) = delete(&a, "sam", &uri).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = delete(&a, "alex", &format!("/imaging/imports/{}", Uuid::new_v4())).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");

    let (s, v) = delete(&a, "alex", &uri).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"import_id": import_id, "removed": true, "dismissed": 2}));
    assert!(imports(&a, alex).await?.is_empty());
    for id in [first, second] {
        let status: String = sqlx::query_scalar("select status from review_item where id = $1")
            .bind(id)
            .fetch_one(&a.rt.pool)
            .await?;
        assert_eq!(status, "dismissed");
    }
    let audited = a
        .count("select count(*) from audit_event where action = 'imaging.remove_upload'")
        .await?;
    assert_eq!(audited, 1);
    assert!(a.rt.blobs.exists(BlobOwner::Profile(alex), &sha));
    assert_eq!(release(&a).await?, 1);
    assert!(!a.rt.blobs.exists(BlobOwner::Profile(alex), &sha), "the zip stayed");
    let (s, v) = delete(&a, "alex", &uri).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    Ok(())
}

#[tokio::test]
async fn closing_the_last_held_study_of_an_upload_removes_the_upload() -> R {
    let a = imaging_app().await?;
    let (import_id, sha) = uploaded(&a).await?;
    let first = held_study(&a, "alex", import_id, "1.2.826.0.1.3680043.10.999.43.7").await?;
    let second = held_study(&a, "alex", import_id, "1.2.826.0.1.3680043.10.999.43.8").await?;
    let (s, v) = a.post("alex", &format!("/review/{first}/dismiss"), None).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"id": first, "status": "dismissed"}));
    assert_eq!(imports(&a, a.family.profile("alex")).await?.len(), 1);
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{second}/reject"),
            Some(json!({"reason": "not Alex"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["upload_removed"], json!(true), "{v}");
    assert!(imports(&a, a.family.profile("alex")).await?.is_empty());
    // the removal is in the audit log as a DELETE's is
    let audited: Vec<(Option<Uuid>, Option<Vec<String>>)> =
        sqlx::query_as("select profile_id, resource_ids from audit_event where action = 'imaging.remove_upload'")
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(
        audited,
        [(Some(a.family.profile("alex")), Some(vec![import_id.to_string()]))]
    );
    assert_eq!(release(&a).await?, 1);
    assert!(!a.rt.blobs.exists(BlobOwner::Profile(a.family.profile("alex")), &sha));
    // reopened, the held study refuses Accept with a message the person can act on
    let (s, v) = a.post("alex", &format!("/review/{second}/reopen"), None).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = a
        .post("alex", &format!("/review/{second}/accept"), Some(json!({})))
        .await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    // a code of its own, so the page says it in the person's language
    assert_eq!(v["detail"]["code"], "upload_removed", "{v}");
    assert!(v.to_string().contains("This upload was removed"), "{v}");
    Ok(())
}

#[tokio::test]
async fn a_failed_dicom_import_in_review_shows_only_to_those_who_may_read_records() -> R {
    let a = imaging_app().await?;
    let payload = json!({"job_id": 1, "kind": "import.dicom", "attempts": 5,
        "error": "OrthancError: Synthetic failure for cd-ortega.zip", "payload_document_id": null});
    let id = item(&a, "carmen", "job_failed", Some(payload), json!({})).await?;
    let other = item(
        &a,
        "carmen",
        "job_failed",
        // a job that names no upload shows to anyone who reviews there; a PDF import with no
        // document shows to nobody (review_shown::job_reader)
        Some(json!({"job_id": 2, "kind": "normalize.rederive", "attempts": 5, "error": "Synthetic"})),
        json!({}),
    )
    .await?;
    let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert!(listed.to_string().contains(&id.to_string()), "{listed}");
    // alex, carmen's caregiver, now reads her labs only: the DICOM failure is withheld, the other is not
    narrow(&a, "alex", "carmen", &["read:summary", "read:labs"]).await?;
    let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert!(!listed.to_string().contains(&id.to_string()), "{listed}");
    assert!(!listed.to_string().contains("cd-ortega"), "{listed}");
    assert!(listed.to_string().contains(&other.to_string()), "{listed}");
    let (s, one) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{one}");
    Ok(())
}

/// Waits until a session of this test's database waits on a lock.
async fn until_a_lock_wait(a: &App) -> anyhow::Result<()> {
    for _ in 0..400 {
        let waiting = a
            .count(
                "select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'",
            )
            .await?;
        if waiting > 0 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("nothing waited on a lock")
}

#[tokio::test]
async fn a_removal_that_finds_a_new_held_study_says_the_upload_changed() -> R {
    let a = imaging_app().await?;
    let (import_id, _) = uploaded(&a).await?;
    held_study(&a, "alex", import_id, "1.2.826.0.1.3680043.10.999.43.7").await?;
    // an accept in flight reads the upload with a shared lock: the removal waits on it
    let mut reading = a.rt.pool.begin().await?;
    sqlx::query("select id from imaging_import where id = $1 for share")
        .bind(import_id)
        .execute(&mut *reading)
        .await?;
    let uri = format!("/imaging/imports/{import_id}");
    let (answer, added) = tokio::join!(delete(&a, "alex", &uri), async {
        until_a_lock_wait(&a).await?;
        // meanwhile a replay of the import holds one more study and ends
        ownhealth_core::review::create_item(
            &mut reading,
            &ownhealth_core::review::ReviewItemIn {
                kind: "imaging_study".into(),
                household_id: Some(a.family.household_id),
                profile_id: Some(a.family.profile("alex")),
                payload: json!({"import_id": import_id, "study_uid": "1.2.826.0.1.3680043.10.999.43.8",
                    "reason": "identity_mismatch"}),
                reasons: vec!["identity_mismatch".into()],
                ref_table: Some("imaging_import".into()),
                ref_id: Some(import_id),
                ..Default::default()
            },
        )
        .await?;
        reading.commit().await?;
        anyhow::Ok(())
    });
    added?;
    let (s, v) = answer?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["detail"]["code"], "upload_changed", "{v}");
    assert_eq!(imports(&a, a.family.profile("alex")).await?.len(), 1);
    Ok(())
}

/// A disc upload holds one connection at a time: its zip's hold commits before the transaction that
/// records the upload opens, so a pool with one connection left still files it.
#[tokio::test]
async fn a_disc_upload_files_on_a_pool_of_one_connection() -> R {
    let mut a = imaging_app().await?;
    a.on_one_connection().await?;
    let zip = zip_of(&[
        ("DICOMDIR", b"synthetic directory"),
        ("DICOM/IM0001", b"synthetic image"),
    ])?;
    let (s, v) = post(
        &a,
        "alex",
        "/imaging/import",
        &[("profile", "alex")],
        &[("disc.zip".into(), zip)],
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(imports(&a, a.family.profile("alex")).await?.len(), 1);
    Ok(())
}
