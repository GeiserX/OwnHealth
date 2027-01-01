//! Lane I: `api/imports.py` (tests/test_app.py): uploads land in the blob store and enqueue the
//! import job; the job list is the caller's and its limit is checked at the edge.

mod lane_i;

use axum::body::Body;
use http::{Request, StatusCode, header};
use lane_i::{App, R, app, glucose_pdf};
use serde_json::json;

fn blob_count(dir: &std::path::Path) -> anyhow::Result<usize> {
    let mut n = 0;
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        n += if p.is_dir() { blob_count(&p)? } else { 1 };
    }
    Ok(n)
}

#[tokio::test]
async fn test_upload_pdf_enqueues_import_and_job_list() -> R {
    let a = app().await?;
    let pdf = glucose_pdf("LN-API");
    let (s, v) = a
        .upload("alex", &[("profile", "alex")], &[("labnorte.pdf", &pdf)])
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let item = v["items"][0].clone();
    assert_eq!(item["kind"], "pdf");
    assert!(item["job_id"].as_i64().is_some(), "{item}");
    assert_eq!(item["duplicate"], json!(false));
    assert_eq!(item["filename"], "labnorte.pdf");
    let sha = item["sha256"].as_str().unwrap_or_default().to_string();
    assert!(a.rt.blobs.exists(
        ownhealth_core::blobs::BlobOwner::Profile(a.family.profile("alex")),
        &sha
    ));
    // the spooled copies are gone
    let left: Vec<_> = std::fs::read_dir(a.rt.settings.blobs_path().join("tmp"))?.collect();
    assert!(left.is_empty(), "{left:?}");

    let (_, again) = a.upload("alex", &[("profile", "alex")], &[("copy.pdf", &pdf)]).await?;
    assert_eq!(again["items"][0]["duplicate"], json!(true));
    assert_eq!(again["items"][0]["document_id"], item["document_id"]);

    let job = item["job_id"].as_i64().unwrap_or_default();
    let (s, jobs) = a.get("alex", &format!("/jobs?ids={job}")).await?;
    assert_eq!(s, StatusCode::OK, "{jobs}");
    let j = &jobs["jobs"][0];
    assert_eq!(j["kind"], "import.pdf");
    assert_eq!(j["state"], "queued");
    // `-> dict`: pydantic's JSON mode, so UTC datetimes end in `Z`
    assert!(j["created_at"].as_str().is_some_and(|t| t.ends_with('Z')), "{j}");
    assert_eq!(j["document_id"], item["document_id"]);
    assert_eq!(j["profile_id"], json!(a.family.profile("alex")));
    let keys: Vec<&String> = j.as_object().map(|m| m.keys().collect()).unwrap_or_default();
    assert_eq!(
        keys,
        [
            "id",
            "kind",
            "state",
            "attempts",
            "max_attempts",
            "last_error",
            "result",
            "created_at",
            "finished_at",
            "profile_id",
            "filename",
            "document_id"
        ]
    );
    // sam has no grant on carmen: a job of carmen's is not his to see
    let carmen_job: i64 = sqlx::query_scalar(
        "insert into job (kind, payload) values ('import.pdf', jsonb_build_object('profile_id', $1::text)) returning id",
    )
    .bind(a.family.profile("carmen").to_string())
    .fetch_one(&a.rt.pool)
    .await?;
    let (_, theirs) = a.get("sam", &format!("/jobs?ids={carmen_job},{job}")).await?;
    let seen: Vec<i64> = theirs["jobs"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|j| j["id"].as_i64())
        .collect();
    assert_eq!(seen, [job]);
    let (_, all) = a.get("alex", &format!("/jobs?ids={carmen_job},{job}")).await?;
    assert_eq!(all["jobs"][0]["id"], json!(carmen_job)); // newest first

    // viewers cannot import, and nothing lands in the store for them
    let before = blob_count(&a.rt.settings.blobs_path().join("sha256"))?;
    let other = glucose_pdf("LN-SAM");
    let (s, v) = a.upload("sam", &[("profile", "alex")], &[("x.pdf", &other)]).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(blob_count(&a.rt.settings.blobs_path().join("sha256"))?, before);

    let (s, v) = a.upload("alex", &[("profile", "alex")], &[("x.txt", b"hello")]).await?;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{v}");
    assert_eq!(v["detail"]["code"], "unsupported_file");

    let audits = a
        .count("select count(*) from audit_event where action = 'import' and tool = 'POST /api/imports'")
        .await?;
    assert_eq!(audits, 2);
    Ok(())
}

/// An upload with a file no importer takes is refused before it lands any file: nothing of it is on
/// disk, so it leaves no removal to queue.
#[tokio::test]
async fn an_upload_refused_for_a_file_no_importer_takes_lands_nothing() -> R {
    use ownhealth_core::blobs::{BlobOwner, HOLD_JOB, REMOVE_UPLOAD_JOB, sha256_of};
    let a = app().await?;
    let alex = a.family.profile("alex");
    let pdf = glucose_pdf("LN-REFUSED");
    let text: &[u8] = b"hola, no es un informe";
    let (s, v) = a
        .upload(
            "alex",
            &[("profile", "alex")],
            &[("informe.pdf", &pdf[..]), ("notas.txt", text)],
        )
        .await?;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{v}");
    let queued: i64 =
        sqlx::query_scalar("select count(*) from job where kind in ($1, $2) and payload->>'profile_id' = $3")
            .bind(REMOVE_UPLOAD_JOB)
            .bind(HOLD_JOB)
            .bind(alex.to_string())
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(queued, 0, "a refused upload queued removals or holds");
    for sha in [sha256_of(&pdf), sha256_of(text)] {
        assert!(
            !a.rt.blobs.exists(BlobOwner::Profile(alex), &sha),
            "{sha} landed although the upload was refused"
        );
    }
    Ok(())
}

/// A keyring folder others may write (a Docker bind mount left 0777 when the VM could not chown it)
/// keeps no key: the upload says the administrator must act, never "the server failed", and stores
/// nothing.
#[cfg(unix)]
#[tokio::test]
async fn test_upload_with_an_unusable_keyring_names_who_must_act() -> R {
    use std::os::unix::fs::PermissionsExt;
    let a = app().await?;
    let keyring = a.rt.settings.keyring_path();
    std::fs::create_dir_all(&keyring)?;
    std::fs::set_permissions(&keyring, std::fs::Permissions::from_mode(0o777))?;
    let (s, v) = a
        .upload(
            "alex",
            &[("profile", "alex")],
            &[("labnorte.pdf", &glucose_pdf("LN-KR"))],
        )
        .await?;
    assert_eq!(
        (s, v["detail"]["code"].clone()),
        (StatusCode::SERVICE_UNAVAILABLE, json!("keys_unavailable")),
        "{v}"
    );
    assert!(v.to_string().contains("administrator"), "{v}");
    // the fixed folder takes the same file, and it is new: the refused upload stored nothing
    std::fs::set_permissions(&keyring, std::fs::Permissions::from_mode(0o700))?;
    let (s, v) = a
        .upload(
            "alex",
            &[("profile", "alex")],
            &[("labnorte.pdf", &glucose_pdf("LN-KR"))],
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"][0]["duplicate"], json!(false), "{v}");
    Ok(())
}

#[tokio::test]
async fn test_upload_needs_both_fields() -> R {
    let a = app().await?;
    let (s, v) = a.upload("alex", &[], &[]).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        v,
        json!({"detail": [
            {"type": "missing", "loc": ["body", "profile"], "msg": "Field required", "input": null},
            {"type": "missing", "loc": ["body", "files"], "msg": "Field required", "input": null},
        ]})
    );
    let (s, v) = a.upload("alex", &[("profile", "alex")], &[]).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["detail"].as_array().map(Vec::len), Some(1));
    // a JSON body is not a form
    let req = Request::post("/imports")
        .header(header::COOKIE, a.cookie("alex").await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))?;
    let (s, v) = a.send(req).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["detail"].as_array().map(Vec::len), Some(2));
    Ok(())
}

#[tokio::test]
async fn test_upload_form_limits_match_starlette() -> R {
    let a = app().await?;
    let bad = json!({"detail": {"code": "bad_request", "message": "There was an error parsing the body"}});
    let pdf = glucose_pdf("LN-LIMIT");
    // a 2 MiB `profile` field is refused before anything reads it, and is never echoed back
    let big = "a".repeat(2 * 1024 * 1024);
    let (s, v) = a.upload("alex", &[("profile", &big)], &[("x.pdf", &pdf)]).await?;
    assert_eq!((s, &v), (StatusCode::BAD_REQUEST, &bad));
    // so is a large unknown field
    let (s, v) = a
        .upload("alex", &[("profile", "alex"), ("note", &big)], &[("x.pdf", &pdf)])
        .await?;
    assert_eq!((s, &v), (StatusCode::BAD_REQUEST, &bad));
    // 1000 non-file parts pass the parser, 1001 do not
    let mut fields = vec![("profile", "alex")];
    fields.extend(std::iter::repeat_n(("note", "x"), 999));
    let (s, v) = a.upload("alex", &fields, &[("x.pdf", &pdf)]).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    fields.push(("note", "x"));
    let (s, v) = a.upload("alex", &fields, &[("x.pdf", &pdf)]).await?;
    assert_eq!((s, &v), (StatusCode::BAD_REQUEST, &bad));
    Ok(())
}

#[tokio::test]
async fn test_jobs_limit_is_checked_at_the_edge() -> R {
    let a = app().await?;
    for bad in ["-1", "0", "201"] {
        let (s, v) = a.get("alex", &format!("/jobs?limit={bad}")).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert_eq!(v["detail"][0]["loc"], json!(["query", "limit"]));
    }
    let (s, v) = a.get("alex", "/jobs?limit=abc").await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        v["detail"][0],
        json!({"type": "int_parsing", "loc": ["query", "limit"],
               "msg": "Input should be a valid integer, unable to parse string as an integer", "input": "abc"})
    );
    let (s, v) = a.get("alex", "/jobs?limit=200").await?;
    assert_eq!((s, v), (StatusCode::OK, json!({"jobs": []})));
    let (s, _) = a.get("alex", "/jobs?ids=x,,3").await?;
    assert_eq!(s, StatusCode::OK);
    Ok(())
}

/// A synthetic Dexcom Clarity export with one reading.
const CLARITY: &[u8] = b"Index,Timestamp (YYYY-MM-DDThh:mm:ss),Event Type,Event Subtype,Patient Info,Device Info,\
Source Device ID,Glucose Value (mg/dL),Insulin Value (u),Carb Value (grams),Duration (hh:mm:ss),\
Glucose Rate of Change (mg/dL/min),Transmitter Time (Long Integer),Transmitter ID\n\
1,2026-11-14T20:00:17,EGV,,,,iOS G7,120,,,,,3456000,7Q2RLX\n";

/// The zone a CGM upload's job carries (`payload.timezone`).
async fn job_zone(a: &lane_i::App, v: &serde_json::Value) -> anyhow::Result<Option<String>> {
    let job = v["items"][0]["job_id"].as_i64().unwrap_or_default();
    Ok(sqlx::query_scalar("select payload->>'timezone' from job where id = $1")
        .bind(job)
        .fetch_one(&a.rt.pool)
        .await?)
}

#[tokio::test]
async fn a_cgm_upload_carries_the_browser_zone_and_no_zone_refuses_an_upload() -> R {
    let a = app().await?;
    let up = |zone: &'static str, name: &'static str, bytes: Vec<u8>| {
        let a = &a;
        async move {
            a.upload(
                "alex",
                &[("profile", "lucia"), ("timezone", zone)],
                &[(name, bytes.as_slice())],
            )
            .await
        }
    };
    let (s, v) = up("Europe/Madrid", "clarity.csv", CLARITY.to_vec()).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(job_zone(&a, &v).await?.as_deref(), Some("Europe/Madrid"));
    // Chromium names India Asia/Calcutta, which the Postgres image does not ship: a PDF goes in, and
    // a CGM export is read in the zone's current name
    let (s, v) = up("Asia/Calcutta", "labnorte.pdf", glucose_pdf("LN-TZ-IN")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"][0]["kind"], "pdf", "{v}");
    let (s, v) = up(
        "Asia/Calcutta",
        "india.csv",
        [CLARITY, b"2,2026-11-14T20:05:17,EGV,,,,iOS G7,121,,,,,3456300,7Q2RLX\n"].concat(),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(job_zone(&a, &v).await?.as_deref(), Some("Asia/Kolkata"));
    // a zone nobody knows refuses nothing: the upload goes in without one, as with no zone at all
    let (s, v) = up("Mars/Olympus", "mars.pdf", glucose_pdf("LN-TZ-MARS")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = up(
        "Mars/Olympus",
        "mars.csv",
        [CLARITY, b"2,2026-11-14T20:10:17,EGV,,,,iOS G7,122,,,,,3456600,7Q2RLX\n"].concat(),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"][0]["kind"], "dexcom_clarity_csv", "{v}");
    assert_eq!(job_zone(&a, &v).await?, None);
    // no zone, or an empty one, is an upload as before
    let (s, v) = up("", "pdf.pdf", glucose_pdf("LN-TZ")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    Ok(())
}

/// A finished CGM import job of a profile, with the details its result carries.
async fn cgm_job(a: &lane_i::App, slug: &str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "insert into job (kind, state, payload, result) values ('import.cgm_csv', 'done', \
         jsonb_build_object('profile_id', $1::text, 'filename', 'clarity.csv'), \
         '{\"accepted\": 8, \"skipped\": 2, \"reasons\": {\"below_sensor_range\": 1}, \
           \"cgm_csv\": {\"vendor\": \"dexcom_clarity\", \"readings\": 8, \"devices\": [\"Dexcom G7\"]}}') returning id",
    )
    .bind(a.family.profile(slug).to_string())
    .fetch_one(&a.rt.pool)
    .await?)
}

/// A wearables import's result counts samples and names devices: only a member who may read wearables
/// on the profile sees it. Anyone else with a grant there still sees the job, with no result.
#[tokio::test]
async fn a_wearables_import_result_shows_only_to_members_who_may_read_wearables() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let result = json!({"accepted": 32, "queued": 0, "skipped": 2, "reasons": {"duplicate": 2}});
    // neither of the two may open every file of the household, so they read the total alone (issue 682)
    let told = json!({"total": 34, "reasons": {}});
    let mut ids = Vec::new();
    for kind in [
        "import.fit",
        "import.gadgetbridge",
        "import.cgm_csv",
        "import.garmin_zip",
        "import.strava_zip",
        "import.fitbit_takeout",
    ] {
        let id: i64 = sqlx::query_scalar(
            "insert into job (kind, state, payload, result, last_error) values ($1, 'done', \
             jsonb_build_object('profile_id', $2::text, 'filename', 'run.fit'), $3, 'prior retry error') returning id",
        )
        .bind(kind)
        .bind(alex.to_string())
        .bind(&result)
        .fetch_one(&a.rt.pool)
        .await?;
        ids.push(id);
    }
    let uri = format!(
        "/jobs?ids={}",
        ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
    );
    let results = |v: &serde_json::Value| -> Vec<(String, serde_json::Value)> {
        v["jobs"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|j| (j["kind"].as_str().unwrap_or_default().to_string(), j["result"].clone()))
            .collect()
    };
    let grant = |sql: &'static str| {
        let pool = a.rt.pool.clone();
        let (sam, alex) = (a.family.profile("sam"), alex);
        async move {
            let user: uuid::Uuid = sqlx::query_scalar("select user_id from profile where id = $1")
                .bind(sam)
                .fetch_one(&pool)
                .await?;
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(user)
                .bind(alex)
                .execute(&pool)
                .await?;
            anyhow::Ok(())
        }
    };
    // the owner, and sam with a grant on alex that holds wearables: every result
    grant(
        "update profile_grant set categories = array_append(array_remove(categories, 'read:wearables'), \
         'read:wearables') where user_id = $1 and profile_id = $2",
    )
    .await?;
    for who in ["alex", "sam"] {
        let (s, v) = a.get(who, &uri).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert!(results(&v).iter().all(|(_, r)| *r == told), "{who}: {v}");
    }
    // without wearables, sam sees the jobs, and the wearables results are gone
    grant(
        "update profile_grant set categories = array_remove(categories, 'read:wearables') \
         where user_id = $1 and profile_id = $2",
    )
    .await?;
    let (s, v) = a.get("sam", &uri).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        results(&v),
        [
            ("import.fitbit_takeout".to_string(), serde_json::Value::Null),
            ("import.strava_zip".to_string(), serde_json::Value::Null),
            ("import.garmin_zip".to_string(), serde_json::Value::Null),
            ("import.cgm_csv".to_string(), serde_json::Value::Null),
            ("import.gadgetbridge".to_string(), serde_json::Value::Null),
            ("import.fit".to_string(), serde_json::Value::Null),
        ]
    );
    for job in v["jobs"].as_array().into_iter().flatten() {
        assert_eq!(job["filename"], json!(null), "{job}");
        assert_eq!(job["last_error"], json!(null), "{job}");
    }
    let (_, owner) = a.get("alex", &uri).await?;
    assert!(
        owner["jobs"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|job| job["filename"] == "run.fit" && job["last_error"] == "prior retry error"),
        "{owner}"
    );
    assert!(results(&owner).iter().all(|(_, r)| *r == told), "{owner}");
    Ok(())
}

/// U-F2: a structured import's job result is the summary its document keeps as `flags.import` (and a
/// C-CDA import's also names the sections), and its filename names the document. So the filename and
/// any error need the scope the document needs, and the result needs read:sensitive too, as the
/// document's flags do: its counts take in items the review list hides. A response that shows a job's
/// filename, error or result writes a read audit row, for every kind. Sam is a viewer on Alex.
#[tokio::test]
async fn a_structured_import_result_follows_what_its_document_shows() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let doc: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes) \
         values ($1, $2, decode($3, 'hex'), 'informe_psiquiatria_alex.xml', 'application/hl7-cda+xml', 3) returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .bind(ownhealth_core::ids::token_hex(32))
    .fetch_one(&a.rt.pool)
    .await?;
    let result = json!({"document_id": doc.to_string(), "accepted": 3, "queued": 32, "skipped": 0,
                        "reasons": {"unmapped": 32}});
    // neither of the two may open every file of the household, so they read the total alone (issue 631)
    let told = json!({"document_id": doc.to_string(), "total": 35, "reasons": {}});
    let mut ids = Vec::new();
    for kind in ["import.ccda", "import.fhir_bundle", "import.apple_health"] {
        let id: i64 = sqlx::query_scalar(
            "insert into job (kind, state, payload, result, last_error) values ($1, 'done', \
             jsonb_build_object('profile_id', $2::text, 'filename', 'informe_psiquiatria_alex.xml'), $3, \
             'prior retry error') returning id",
        )
        .bind(kind)
        .bind(alex.to_string())
        .bind(&result)
        .fetch_one(&a.rt.pool)
        .await?;
        ids.push(id);
    }
    let uri = format!(
        "/jobs?ids={}",
        ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
    );
    let sam_on_alex = |categories: &'static [&'static str]| {
        let pool = a.rt.pool.clone();
        let (sam, alex) = (a.family.user("sam"), alex);
        async move {
            sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
                .bind(sam)
                .bind(alex)
                .bind(categories)
                .execute(&pool)
                .await?;
            anyhow::Ok(())
        }
    };
    // (result, filename, last_error) of each job, as `who` gets them
    let seen = |v: &serde_json::Value| -> Vec<(serde_json::Value, serde_json::Value, serde_json::Value)> {
        v["jobs"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|j| (j["result"].clone(), j["filename"].clone(), j["last_error"].clone()))
            .collect()
    };
    let null = serde_json::Value::Null;
    let (name, error) = (json!("informe_psiquiatria_alex.xml"), json!("prior retry error"));
    let newest_first: Vec<String> = ids.iter().rev().map(i64::to_string).collect();
    let mut reads = Vec::new();
    for (grant, expected) in [
        (&["read:summary"][..], (null.clone(), null.clone(), null.clone())),
        (
            &["read:summary", "read:records"][..],
            (null.clone(), name.clone(), error.clone()),
        ),
        (
            &["read:summary", "read:records", "read:sensitive"][..],
            (told.clone(), name.clone(), error.clone()),
        ),
    ] {
        sam_on_alex(grant).await?;
        let (s, v) = a.get("sam", &uri).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        let got = seen(&v);
        assert_eq!(got.len(), 3, "{v}");
        assert!(got.iter().all(|j| *j == expected), "{grant:?}: {v}");
        // a response that shows a filename, an error or a result writes one read row naming every job,
        // even with the result withheld; one that shows none of them writes none (the grants widen, so
        // the rows only add up)
        if !expected.1.is_null() {
            reads.push((Some(alex), newest_first.clone()));
        }
        assert_eq!(job_reads(&a, a.family.user("sam")).await?, reads, "{grant:?}");
    }
    let (_, owner) = a.get("alex", &uri).await?;
    assert!(
        seen(&owner)
            .iter()
            .all(|j| *j == (told.clone(), name.clone(), error.clone())),
        "{owner}"
    );
    assert_eq!(
        job_reads(&a, a.family.user("alex")).await?,
        [(Some(alex), newest_first)]
    );
    Ok(())
}

/// The `GET /api/jobs` read rows of `actor`: (profile, job ids).
async fn job_reads(a: &App, actor: uuid::Uuid) -> anyhow::Result<Vec<(Option<uuid::Uuid>, Vec<String>)>> {
    Ok(sqlx::query_as(
        "select profile_id, resource_ids from audit_event \
         where tool = 'GET /api/jobs' and action = 'read' and actor_id = $1",
    )
    .bind(actor)
    .fetch_all(&a.rt.pool)
    .await?)
}

/// `GET /documents/{id}/file` as `who`: status, headers and the bytes.
async fn file_as(a: &App, who: &str, id: uuid::Uuid) -> anyhow::Result<(StatusCode, http::HeaderMap, Vec<u8>)> {
    let req = Request::get(format!("/documents/{id}/file"))
        .header(header::COOKIE, a.cookie(who).await?)
        .body(Body::empty())?;
    a.send_raw(req).await
}

/// A raw wearables export (a FIT activity file, a Gadgetbridge database) holds every reading of a device,
/// and a FIT file held the route: it is listed, opened and downloaded only with `read:wearables`;
/// `read:records` is not enough. The answer is the one every document type gives for a missing scope.
#[tokio::test]
async fn a_wearables_document_needs_read_wearables_to_be_listed_opened_or_downloaded() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let household: uuid::Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&a.rt.pool)
        .await?;
    let mut docs = Vec::new();
    for (name, mime, doc_type, bytes) in [
        ("run.fit", "application/vnd.ant.fit", "wearables", &b"a FIT file"[..]),
        (
            "Gadgetbridge.db",
            "application/vnd.sqlite3",
            "wearables",
            &b"a Gadgetbridge database"[..],
        ),
        ("letter.pdf", "application/pdf", "other", &b"a letter"[..]),
    ] {
        let sha =
            a.rt.blobs
                .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), bytes)?;
        let id: uuid::Uuid = sqlx::query_scalar(
            "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type) \
             values ($1, $2, decode($3, 'hex'), $4, $5, $6, $7) returning id",
        )
        .bind(household)
        .bind(alex)
        .bind(&sha)
        .bind(name)
        .bind(mime)
        .bind(i64::try_from(bytes.len())?)
        .bind(doc_type)
        .fetch_one(&a.rt.pool)
        .await?;
        docs.push((id, bytes));
    }
    let [(fit, _), (gadgetbridge, _), (letter, _)] = docs[..] else {
        anyhow::bail!("three documents");
    };
    let grant = |categories: &'static [&'static str]| {
        let pool = a.rt.pool.clone();
        let (sam, alex) = (a.family.profile("sam"), alex);
        async move {
            let user: uuid::Uuid = sqlx::query_scalar("select user_id from profile where id = $1")
                .bind(sam)
                .fetch_one(&pool)
                .await?;
            sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
                .bind(user)
                .bind(alex)
                .bind(categories)
                .execute(&pool)
                .await?;
            anyhow::Ok(())
        }
    };
    let listed = |v: &serde_json::Value| -> Vec<String> {
        v["items"]
            .as_array()
            .map(|a| a.iter().filter_map(|d| d["id"].as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    // records and labs, no wearables: the letter only
    grant(&["read:summary", "read:records", "read:labs"]).await?;
    let (s, v) = a.get("sam", "/profiles/alex/documents").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(listed(&v), [letter.to_string()]);
    for (id, bytes) in &docs[..2] {
        let (s, v) = a.get("sam", &format!("/documents/{id}")).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
        assert!(v.to_string().contains("This needs read:wearables."), "{v}");
        let (s, _, body) = file_as(&a, "sam", *id).await?;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert!(!body.windows(bytes.len()).any(|w| w == *bytes), "the bytes went out");
    }
    // with wearables: all three, and the files
    grant(&["read:summary", "read:records", "read:labs", "read:wearables"]).await?;
    let (_, v) = a.get("sam", "/profiles/alex/documents").await?;
    let mut ids = listed(&v);
    ids.sort();
    let mut want = vec![fit.to_string(), gadgetbridge.to_string(), letter.to_string()];
    want.sort();
    assert_eq!(ids, want);
    for (id, bytes) in &docs {
        let (s, v) = a.get("sam", &format!("/documents/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        let (s, _, body) = file_as(&a, "sam", *id).await?;
        assert_eq!((s, body.as_slice()), (StatusCode::OK, *bytes));
    }
    // wearables without records: the exports, not the letter
    grant(&["read:summary", "read:labs", "read:wearables"]).await?;
    let (_, v) = a.get("sam", "/profiles/alex/documents").await?;
    let mut ids = listed(&v);
    ids.sort();
    let mut want = vec![fit.to_string(), gadgetbridge.to_string()];
    want.sort();
    assert_eq!(ids, want);
    let (s, _) = a.get("sam", &format!("/documents/{letter}")).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // wearables only: the list holds the exports, as each one opens by its id
    grant(&["read:summary", "read:wearables"]).await?;
    let (s, v) = a.get("sam", "/profiles/alex/documents").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let mut ids = listed(&v);
    ids.sort();
    assert_eq!(ids, want);
    // The refusal names every scope that lists documents.
    grant(&["read:summary"]).await?;
    let (s, v) = a.get("sam", "/profiles/alex/documents").await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(
        v.to_string()
            .contains("This needs read:labs, read:records, read:wearables or read:genome."),
        "{v}"
    );
    Ok(())
}

/// Migration 1221 moves the wearables exports stored before it to `doc_type` `wearables`: a Gadgetbridge
/// import (its flag or its mime) and a FIT file; any other document keeps its type.
#[tokio::test]
async fn the_migration_moves_stored_wearables_exports_to_their_type() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let household: uuid::Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&a.rt.pool)
        .await?;
    let mut ids = Vec::new();
    for (i, (mime, flags)) in [
        ("application/octet-stream", json!({"gadgetbridge": {"devices": 1}})),
        ("application/vnd.sqlite3", json!({})),
        ("application/vnd.ant.fit", json!({})),
        ("application/pdf", json!({})),
    ]
    .into_iter()
    .enumerate()
    {
        let sha = a.rt.blobs.put_bytes(
            ownhealth_core::blobs::BlobOwner::Profile(alex),
            format!("export {i}").as_bytes(),
        )?;
        let id: uuid::Uuid = sqlx::query_scalar(
            "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, flags) \
             values ($1, $2, decode($3, 'hex'), $4, 8, 'other', $5) returning id",
        )
        .bind(household)
        .bind(alex)
        .bind(&sha)
        .bind(mime)
        .bind(&flags)
        .fetch_one(&a.rt.pool)
        .await?;
        ids.push(id);
    }
    sqlx::raw_sql(include_str!("../../../../migrations/1221_wearables_documents.sql"))
        .execute(&a.rt.pool)
        .await?;
    let mut types = Vec::new();
    for id in &ids {
        let t: Option<String> = sqlx::query_scalar("select doc_type from document where id = $1")
            .bind(id)
            .fetch_one(&a.rt.pool)
            .await?;
        types.push(t.unwrap_or_default());
    }
    assert_eq!(types, ["wearables", "wearables", "wearables", "other"]);
    Ok(())
}

/// A document of Alex dated `day`, of `doc_type`, with an optional provider.
async fn dated_document(
    a: &App,
    name: &str,
    day: &str,
    doc_type: &str,
    provider: Option<&str>,
) -> anyhow::Result<uuid::Uuid> {
    let alex = a.family.profile("alex");
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), name.as_bytes())?;
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, \
         provider_name, collected_at) \
         values ($1, $2, decode($3, 'hex'), $4, 'application/octet-stream', 8, $5, $6, ($7::date)::timestamptz) \
         returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .bind(&sha)
    .bind(name)
    .bind(doc_type)
    .bind(provider)
    .bind(day)
    .fetch_one(&a.rt.pool)
    .await?)
}

#[tokio::test]
async fn a_cgm_import_result_reaches_only_those_who_may_read_wearables() -> R {
    let a = app().await?;
    // alex is carmen's caregiver (no read:wearables) and lucia's guardian (every scope)
    let (carmen, lucia) = (cgm_job(&a, "carmen").await?, cgm_job(&a, "lucia").await?);
    let (s, v) = a.get("alex", &format!("/jobs?ids={carmen},{lucia}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let by_id = |id: i64| {
        v["jobs"]
            .as_array()
            .and_then(|j| j.iter().find(|x| x["id"] == json!(id)).cloned())
            .unwrap_or_default()
    };
    // The caregiver can still follow the job state. Wearable details require the category grant.
    assert_eq!(by_id(carmen)["state"], "done", "{v}");
    assert!(by_id(carmen)["filename"].is_null(), "{v}");
    assert!(by_id(carmen)["result"].is_null(), "{v}");
    assert_eq!(by_id(lucia)["filename"], "clarity.csv", "{v}");
    assert_eq!(
        by_id(lucia)["result"]["cgm_csv"]["devices"],
        json!(["Dexcom G7"]),
        "{v}"
    );
    // with read:wearables on carmen, the result is there
    let mut c = a.conn().await?;
    let cats = ownhealth_core::access::scope_set(["read:summary", "read:records", "read:wearables"]);
    ownhealth_core::access::set_grant(
        &mut c,
        a.family.user("alex"),
        a.family.profile("carmen"),
        "caregiver",
        Some(&cats),
        None,
        None,
    )
    .await?;
    drop(c);
    let (_, v) = a.get("alex", &format!("/jobs?ids={carmen}")).await?;
    assert_eq!(v["jobs"][0]["result"]["reasons"]["below_sensor_range"], json!(1), "{v}");
    Ok(())
}

/// Sam's grant on Alex, as these categories.
async fn grant_sam(a: &App, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// A FIT document is dated by its first activity, but a run is no medical record: monthly runs hide no
/// hole in the record, no gap cites one to a member who may not read wearables, a run with the
/// provider's name clears no visit, and a run is no evidence that a gap was closed.
#[tokio::test]
async fn a_wearables_export_is_no_record_fact_and_no_gap_cites_it() -> R {
    let a = app().await?;
    grant_sam(&a, &["read:summary", "read:records"]).await?;
    let letter = dated_document(&a, "letter-a.pdf", "2001-01-10", "other", None).await?;
    dated_document(&a, "letter-b.pdf", "2003-06-10", "other", None).await?;
    let mut runs = Vec::new();
    for m in 0..28 {
        let (y, mo) = (2001 + (m + 1) / 12, (m + 1) % 12 + 1);
        let day = format!("{y}-{mo:02}-15");
        runs.push(dated_document(&a, &format!("run-{m}.fit"), &day, "wearables", None).await?);
    }
    let holes = |v: &serde_json::Value| -> Vec<String> {
        v["items"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|i| i["rule"] == "records_hole")
                    .filter_map(|i| i["key"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let uri = "/profiles/alex/gaps?lang=en&as_of=2004-01-01";
    for who in ["sam", "alex"] {
        let (s, v) = a.get(who, uri).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        // the 881 days between the two letters are still a hole, whatever the runs say
        assert_eq!(holes(&v), ["hole:2001-01-10:2003-06-10"], "{who}: {v}");
        let body = v.to_string();
        assert!(runs.iter().all(|r| !body.contains(&r.to_string())), "{who}: {v}");
    }
    // a run is no evidence that the hole was closed; the letter that bounds it is
    let due = "/profiles/alex/due/gap:hole:2001-01-10:2003-06-10/decision";
    let (s, v) = a
        .post(
            "alex",
            due,
            Some(json!({"kind": "done", "evidence": {"table": "document", "id": runs[20]}})),
        )
        .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v.to_string().contains("evidence_refused"), "{v}");
    let (s, v) = a
        .post(
            "alex",
            due,
            Some(json!({"kind": "done", "evidence": {"table": "document", "id": letter}})),
        )
        .await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    // a visit typed by hand with no report: a run that names the clinic on that day clears nothing
    let body = json!({"period_start": "2002-03-05T09:30:00Z", "reason_text": "Knee",
                      "provider_name": "Clínica Sur"});
    let (s, v) = a.post("alex", "/profiles/alex/records/visit", Some(body)).await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    dated_document(&a, "clinic-run.fit", "2002-03-05", "wearables", Some("Clínica Sur")).await?;
    let (_, v) = a.get("alex", uri).await?;
    let visits: Vec<&serde_json::Value> = v["items"]
        .as_array()
        .map(|a| a.iter().filter(|i| i["rule"] == "visit_without_report").collect())
        .unwrap_or_default();
    assert_eq!(visits.len(), 1, "{v}");
    // the control: the clinic's own report clears it
    dated_document(&a, "clinic-report.pdf", "2002-03-05", "other", Some("Clínica Sur")).await?;
    let (_, v) = a.get("alex", uri).await?;
    assert!(
        v["items"]
            .as_array()
            .is_some_and(|a| a.iter().all(|i| i["rule"] != "visit_without_report")),
        "{v}"
    );
    Ok(())
}

/// The timeline shows the documents of the record, never a raw wearables export, to a member with
/// read:records and to the owner alike.
#[tokio::test]
async fn the_timeline_shows_no_wearables_export() -> R {
    let a = app().await?;
    grant_sam(&a, &["read:summary", "read:records"]).await?;
    let letter = dated_document(&a, "letter.pdf", "2024-03-01", "other", None).await?;
    let run = dated_document(&a, "run.fit", "2024-03-02", "wearables", None).await?;
    for who in ["sam", "alex"] {
        let (s, v) = a.get(who, "/profiles/alex/timeline").await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        let docs: Vec<String> = v["events"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|e| e["type"] == "document")
                    .filter_map(|e| e["document_id"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert!(docs.contains(&letter.to_string()), "{who}: {v}");
        assert!(!v.to_string().contains(&run.to_string()), "{who}: {v}");
    }
    Ok(())
}

/// The ids in a JSON answer's text: whether `id` appears anywhere in it.
fn mentions(v: &serde_json::Value, id: uuid::Uuid) -> bool {
    v.to_string().contains(&id.to_string())
}

/// A CGM CSV export holds every glucose reading of its sensors: its import stores it as a wearables
/// document, so a member without read:wearables cannot list, open or download it, and no member sees it
/// on the timeline or in the gaps; one with read:wearables lists, opens and downloads it.
#[tokio::test]
async fn a_cgm_export_is_a_wearables_document() -> R {
    let a = app().await?;
    ownhealth_devices::register();
    let (s, v) = a
        .upload(
            "alex",
            &[("profile", "alex"), ("timezone", "Europe/Madrid")],
            &[("clarity.csv", CLARITY)],
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let kinds = ["import.cgm_csv".to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    let (doc, doc_type): (uuid::Uuid, Option<String>) =
        sqlx::query_as("select id, doc_type from document where profile_id = $1 and filename = 'clarity.csv'")
            .bind(a.family.profile("alex"))
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(doc_type.as_deref(), Some("wearables"));
    // dated, so the timeline and the gaps could show it
    sqlx::query("update document set collected_at = '2024-03-02' where id = $1")
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
    let listed = |v: &serde_json::Value| {
        v["items"]
            .as_array()
            .is_some_and(|i| i.iter().any(|d| d["id"] == json!(doc.to_string())))
    };
    let elsewhere = |who: &'static str| {
        let a = &a;
        async move {
            let (s, t) = a.get(who, "/profiles/alex/timeline").await?;
            assert_eq!(s, StatusCode::OK, "{t}");
            let (s, g) = a.get(who, "/profiles/alex/gaps?lang=en").await?;
            assert_eq!(s, StatusCode::OK, "{g}");
            anyhow::Ok(mentions(&t, doc) || mentions(&g, doc))
        }
    };
    // records and labs, no wearables: not listed, not opened, not downloaded
    grant_sam(&a, &["read:summary", "read:records", "read:labs"]).await?;
    let (s, v) = a.get("sam", "/profiles/alex/documents").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!listed(&v), "{v}");
    let (s, v) = a.get("sam", &format!("/documents/{doc}")).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(v.to_string().contains("This needs read:wearables."), "{v}");
    let (s, _, body) = file_as(&a, "sam", doc).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(!body.windows(CLARITY.len()).any(|w| w == CLARITY), "the bytes went out");
    assert!(!elsewhere("sam").await?);
    // with wearables: listed, opened and downloaded; still no record fact on the timeline or in the gaps
    grant_sam(&a, &["read:summary", "read:records", "read:labs", "read:wearables"]).await?;
    let (_, v) = a.get("sam", "/profiles/alex/documents").await?;
    assert!(listed(&v), "{v}");
    let (s, v) = a.get("sam", &format!("/documents/{doc}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["flags"]["cgm_csv"]["unit"], json!("mg/dL"), "{v}");
    let (s, _, body) = file_as(&a, "sam", doc).await?;
    assert_eq!((s, body.as_slice()), (StatusCode::OK, CLARITY));
    assert!(!elsewhere("sam").await?);
    assert!(!elsewhere("alex").await?);
    // the control: the same document as a record shows on the owner's timeline
    sqlx::query("update document set doc_type = 'other' where id = $1")
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
    assert!(elsewhere("alex").await?);
    Ok(())
}

/// Migration 1292 moves the CGM CSV exports stored before it (`flags.cgm_csv`) to `doc_type`
/// `wearables`; another CSV document keeps its type.
#[tokio::test]
async fn the_migration_moves_stored_cgm_exports_to_the_wearables_type() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut ids = Vec::new();
    for (i, flags) in [
        json!({"cgm_csv": {"vendor": "libreview", "readings": 13}, "import": {"accepted": 13}}),
        json!({"cgm_csv": {"vendor": "dexcom_clarity"}}),
        json!({"import": {"accepted": 0}}),
    ]
    .into_iter()
    .enumerate()
    {
        let sha = a.rt.blobs.put_bytes(
            ownhealth_core::blobs::BlobOwner::Profile(alex),
            format!("csv {i}").as_bytes(),
        )?;
        let id: uuid::Uuid = sqlx::query_scalar(
            "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, flags) \
             values ($1, $2, decode($3, 'hex'), 'text/csv', 5, 'other', $4) returning id",
        )
        .bind(a.family.household_id)
        .bind(alex)
        .bind(&sha)
        .bind(&flags)
        .fetch_one(&a.rt.pool)
        .await?;
        ids.push(id);
    }
    for _ in 0..2 {
        sqlx::raw_sql(include_str!("../../../../migrations/1292_cgm_documents.sql"))
            .execute(&a.rt.pool)
            .await?;
    }
    let mut types = Vec::new();
    for id in &ids {
        let t: Option<String> = sqlx::query_scalar("select doc_type from document where id = $1")
            .bind(id)
            .fetch_one(&a.rt.pool)
            .await?;
        types.push(t.unwrap_or_default());
    }
    assert_eq!(types, ["wearables", "wearables", "other"]);
    Ok(())
}

/// Store a CGM export on a profile and import it in `zone`, as the upload job does when the server has no
/// `OWNHEALTH_TIMEZONE` and the browser sent `zone`.
async fn cgm_export_in(a: &App, slug: &str, bytes: &[u8], zone: &str) -> anyhow::Result<uuid::Uuid> {
    let profile = a.family.profile(slug);
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile), bytes)?;
    let payload = json!({
        "profile_id": profile.to_string(),
        "household_id": a.family.household_id.to_string(),
        "blob_sha256": sha,
        "filename": "clarity.csv",
    });
    let mut tx = a.rt.pool.begin().await?;
    // the export key before the file is filed, as the import job takes it: a file claim comes after
    // every export key in the lock order
    ownhealth_ingest_structured::retract::lock_exports(&mut tx, profile, "cgm_csv").await?;
    let doc = ownhealth_ingest_structured::jobs::document_of_type(
        &mut tx,
        &a.rt.blobs,
        &payload,
        "text/csv",
        "upload",
        ownhealth_core::documents::WEARABLES_DOC_TYPE,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    ownhealth_devices::cgm_csv::import_cgm_csv(&mut tx, &a.rt.blobs, doc, None, Some(zone)).await?;
    tx.commit().await?;
    Ok(doc)
}

#[tokio::test]
async fn only_an_explicit_timezone_reread_moves_a_cgm_upload() -> R {
    let a = app().await?;
    ownhealth_devices::register();
    let doc = cgm_export_in(&a, "lucia", CLARITY, "Europe/Madrid").await?;
    for (reread, expected) in [("false", 60), ("true", -300)] {
        let (status, result) = a
            .upload(
                "alex",
                &[
                    ("profile", "lucia"),
                    ("timezone", "America/New_York"),
                    ("timezone_reread", reread),
                ],
                &[("clarity.csv", CLARITY)],
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{result}");
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, None).await?;
        let offsets: Vec<Option<i16>> =
            sqlx::query_scalar("select tz_offset_min from wearable_sample where document_id = $1")
                .bind(doc)
                .fetch_all(&a.rt.pool)
                .await?;
        assert_eq!(offsets, [Some(expected)], "timezone_reread={reread}");
    }
    Ok(())
}

/// A running CGM import holds its profile's export lock and then writes the document row. Moving that
/// export through the API waits for the lock before it locks the row, so the move and the import run
/// one after the other: neither is aborted as a deadlock (40P01).
#[tokio::test]
async fn moving_a_cgm_export_while_its_import_runs_waits_for_the_import() -> R {
    let a = app().await?;
    ownhealth_devices::register();
    let alex = a.family.profile("alex");
    // the export as its first import reads it, in Madrid: the test names the zone itself, so a host that
    // sets OWNHEALTH_TIMEZONE (which an upload job reads first) gets the same instants
    let doc = cgm_export_in(&a, "alex", CLARITY, "Europe/Madrid").await?;
    // an import of the profile's exports runs: it holds the lock
    let mut import = a.rt.pool.begin().await?;
    ownhealth_ingest_structured::retract::lock_exports(&mut import, alex, "cgm_csv").await?;
    let path = format!("/documents/{doc}/assign");
    let (moved, imported) = tokio::join!(a.post("alex", &path, Some(json!({"profile": "lucia"}))), async {
        // once the move waits for the lock, the import writes the document row and commits; a move that
        // never waits fails the test
        let mut waited = false;
        for _ in 0..100 {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and wait_event = 'advisory' and query like '%pg_advisory_xact_lock%'",
            )
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting > 0 {
                waited = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        anyhow::ensure!(waited, "the move never waited for the running import's export lock");
        sqlx::query("update document set flags = flags || '{\"cgm_csv_seen\": true}' where id = $1")
            .bind(doc)
            .execute(&mut *import)
            .await?;
        import.commit().await?;
        anyhow::Ok(())
    });
    imported?;
    let (s, v) = moved?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (owner, seen): (Option<uuid::Uuid>, bool) =
        sqlx::query_as("select profile_id, flags ? 'cgm_csv_seen' from document where id = $1")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!((owner, seen), (Some(a.family.profile("lucia")), true));
    // the move imports the export again for Lucía, in the zone its file was read in (Madrid, +60)
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, None).await?;
    let jobs: Vec<(String, String)> = sqlx::query_as(
        "select kind, state from job where payload->>'document_id' = $1 and payload->>'profile_id' = $2",
    )
    .bind(doc.to_string())
    .bind(a.family.profile("lucia").to_string())
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(jobs, [("import.cgm_csv".to_string(), "done".to_string())]);
    let held: Vec<(uuid::Uuid, chrono::DateTime<chrono::Utc>, Option<i16>)> =
        sqlx::query_as("select profile_id, t, tz_offset_min from wearable_sample where document_id = $1")
            .bind(doc)
            .fetch_all(&a.rt.pool)
            .await?;
    let at = chrono::DateTime::parse_from_rfc3339("2026-11-14T19:00:17Z")?.with_timezone(&chrono::Utc);
    assert_eq!(held, [(a.family.profile("lucia"), at, Some(60))]);
    let zone: serde_json::Value = sqlx::query_scalar("select flags->'cgm_csv'->'timezone' from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(zone, json!("Europe/Madrid"));
    Ok(())
}

/// An export that moved on before the job of its first move ran (Lucía to Alex, then back to Lucía): that
/// job is Alex's (its payload names her, and /jobs shows its result to those who read Alex's wearables),
/// so it reads nothing of the export, now Lucía's, and its result counts none of Lucía's readings. The
/// job of the second move imports the export for Lucía.
#[tokio::test]
async fn the_job_of_a_move_the_export_has_left_reads_nothing_of_its_new_owner() -> R {
    let a = app().await?;
    ownhealth_devices::register();
    let kinds = ["import.cgm_csv".to_string()];
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    // Lucía holds another export with the same reading, and the export that moves
    let longer = [CLARITY, b"2,2026-11-14T20:05:17,EGV,,,,iOS G7,121,,,,,3456300,7Q2RLX\n"].concat();
    for (name, bytes) in [("longer.csv", longer.as_slice()), ("clarity.csv", CLARITY)] {
        let (s, v) = a
            .upload(
                "alex",
                &[("profile", "lucia"), ("timezone", "Europe/Madrid")],
                &[(name, bytes)],
            )
            .await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    }
    let doc: uuid::Uuid =
        sqlx::query_scalar("select id from document where profile_id = $1 and filename = 'clarity.csv'")
            .bind(lucia)
            .fetch_one(&a.rt.pool)
            .await?;
    // two moves before any job runs: to Alex, then back to Lucía
    let path = format!("/documents/{doc}/assign");
    for to in ["alex", "lucia"] {
        let (s, v) = a.post("alex", &path, Some(json!({"profile": to}))).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    let result = |profile: uuid::Uuid| {
        let a = &a;
        async move {
            let r: (String, serde_json::Value) = sqlx::query_as(
                "select state, coalesce(result, 'null') from job where kind = 'import.cgm_csv' \
                 and payload->>'document_id' = $1 and payload->>'profile_id' = $2",
            )
            .bind(doc.to_string())
            .bind(profile.to_string())
            .fetch_one(&a.rt.pool)
            .await?;
            anyhow::Ok(r)
        }
    };
    let (state, moved) = result(alex).await?;
    assert_eq!(state, "done", "{moved}");
    assert_eq!(moved["cgm_csv"], serde_json::Value::Null, "{moved}");
    assert_eq!(
        (&moved["accepted"], &moved["reasons"]),
        (&json!(0), &json!({"moved": 1})),
        "{moved}"
    );
    let (state, back) = result(lucia).await?;
    assert_eq!(state, "done", "{back}");
    assert_eq!(back["cgm_csv"]["duplicates"], json!(1), "{back}");
    let (owner, imported): (Option<uuid::Uuid>, bool) =
        sqlx::query_as("select profile_id, flags ? 'cgm_csv' and flags ? 'import' from document where id = $1")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!((owner, imported), (Some(lucia), true));
    Ok(())
}

/// The same bytes stored before as a document of another type (a CSV kept as a record), then uploaded as
/// a CGM export: the CGM import attaches no reading to that row and says why. A document of another type
/// that carries CGM import flags (one stored before this rule) still needs read:wearables to be listed,
/// opened or downloaded.
#[tokio::test]
async fn a_cgm_export_never_reads_into_a_document_of_another_type() -> R {
    let a = app().await?;
    ownhealth_devices::register();
    let alex = a.family.profile("alex");
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), CLARITY)?;
    let doc: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type) \
         values ($1, $2, decode($3, 'hex'), 'notes.csv', 'text/csv', $4, 'other') returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .bind(&sha)
    .bind(CLARITY.len() as i64)
    .fetch_one(&a.rt.pool)
    .await?;
    let (s, v) = a
        .upload(
            "alex",
            &[("profile", "alex"), ("timezone", "Europe/Madrid")],
            &[("clarity.csv", CLARITY)],
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let kinds = ["import.cgm_csv".to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    let (state, err): (String, Option<String>) = sqlx::query_as("select state, last_error from job where id = $1")
        .bind(v["items"][0]["job_id"].as_i64())
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "dead", "{err:?}");
    assert!(
        err.as_deref()
            .is_some_and(|e| e.contains("already stored on this profile as another kind of document")),
        "{err:?}"
    );
    let (doc_type, cgm, held): (Option<String>, bool, i64) = sqlx::query_as(
        "select doc_type, flags ? 'cgm_csv', (select count(*) from wearable_sample where document_id = d.id) \
         from document d where id = $1",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!((doc_type.as_deref(), cgm, held), (Some("other"), false, 0));
    Ok(())
}

/// A document of another type that carries CGM import flags (one stored before the CGM import refused
/// such a row) holds every reading of the export: it needs read:wearables to be listed, opened or
/// downloaded, as a wearables document does.
#[tokio::test]
async fn a_document_with_cgm_flags_needs_read_wearables_whatever_its_type() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), CLARITY)?;
    let doc: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type) \
         values ($1, $2, decode($3, 'hex'), 'notes.csv', 'text/csv', $4, 'other') returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .bind(&sha)
    .bind(CLARITY.len() as i64)
    .fetch_one(&a.rt.pool)
    .await?;
    sqlx::query(
        "update document set flags = flags || '{\"cgm_csv\": {\"vendor\": \"dexcom_clarity\", \"readings\": 1}}' \
         where id = $1",
    )
    .bind(doc)
    .execute(&a.rt.pool)
    .await?;
    let listed = |v: &serde_json::Value| {
        v["items"]
            .as_array()
            .is_some_and(|i| i.iter().any(|d| d["id"] == json!(doc.to_string())))
    };
    grant_sam(&a, &["read:summary", "read:records", "read:labs"]).await?;
    let (s, v) = a.get("sam", "/profiles/alex/documents").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!listed(&v), "{v}");
    let (s, v) = a.get("sam", &format!("/documents/{doc}")).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(v.to_string().contains("This needs read:wearables."), "{v}");
    let (s, _, body) = file_as(&a, "sam", doc).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(!body.windows(CLARITY.len()).any(|w| w == CLARITY), "the bytes went out");
    // with read:wearables it is listed, opened and downloaded
    grant_sam(&a, &["read:summary", "read:records", "read:labs", "read:wearables"]).await?;
    let (_, v) = a.get("sam", "/profiles/alex/documents").await?;
    assert!(listed(&v), "{v}");
    let (s, v) = a.get("sam", &format!("/documents/{doc}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["flags"]["cgm_csv"], json!({"vendor": "dexcom_clarity"}), "{v}");
    let (s, _, body) = file_as(&a, "sam", doc).await?;
    assert_eq!((s, body.as_slice()), (StatusCode::OK, CLARITY));
    Ok(())
}

/// A retraction that waits for a move of the export (the move holds the export lock until it commits)
/// checks the caller's permission on the owner the move leaves the export with. Sam may change Lucía's
/// records but only view Alex's: once the export is Alex's, his retraction is refused and the export
/// stays active.
#[tokio::test]
async fn a_retraction_that_waited_for_a_move_checks_the_permission_on_the_new_owner() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let doc = cgm_export_in(&a, "lucia", CLARITY, "Europe/Madrid").await?;
    // a move to Alex, held before its commit, with its locks in the order the assign route takes them
    let mut mv = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut mv, &a.rt.blobs, doc, alex, a.family.user("alex"), None)
        .await?;
    let path = format!("/documents/{doc}/retract");
    let (retracted, moved) = tokio::join!(a.post("sam", &path, Some(json!({"reason": "wrong file"}))), async {
        // once the retraction waits for the export lock, the move commits
        let mut waited = false;
        for _ in 0..100 {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and wait_event = 'advisory' and query like '%pg_advisory_xact_lock%'",
            )
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting > 0 {
                waited = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        anyhow::ensure!(waited, "the retraction never waited for the move's export lock");
        mv.commit().await?;
        anyhow::Ok(())
    });
    moved?;
    let (s, v) = retracted?;
    let (owner, status): (Option<uuid::Uuid>, String) =
        sqlx::query_as("select profile_id, status from document where id = $1")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!((owner, status.as_str()), (Some(alex), "active"), "{s} {v}");
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    Ok(())
}

/// A move's run is marked done only after its work commits. A move back to that run's profile in
/// between (Lucía to Alex, back to Lucía, then to Alex again while Alex's first run is still marked
/// running) queues one more run after it, so the export ends on Alex with its reading.
#[tokio::test]
async fn a_move_while_a_run_for_its_profile_is_still_marked_running_imports_after_it() -> R {
    let a = app().await?;
    ownhealth_devices::register();
    let kinds = ["import.cgm_csv".to_string()];
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    // Lucía holds another export with the same reading, and the export that moves
    let longer = [CLARITY, b"2,2026-11-14T20:05:17,EGV,,,,iOS G7,121,,,,,3456300,7Q2RLX\n"].concat();
    for (name, bytes) in [("longer.csv", longer.as_slice()), ("clarity.csv", CLARITY)] {
        let (s, v) = a
            .upload(
                "alex",
                &[("profile", "lucia"), ("timezone", "Europe/Madrid")],
                &[(name, bytes)],
            )
            .await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    }
    let doc: uuid::Uuid =
        sqlx::query_scalar("select id from document where profile_id = $1 and filename = 'clarity.csv'")
            .bind(lucia)
            .fetch_one(&a.rt.pool)
            .await?;
    let path = format!("/documents/{doc}/assign");
    for to in ["alex", "lucia"] {
        let (s, v) = a.post("alex", &path, Some(json!({"profile": to}))).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    // Alex's run: the export has left Alex, so it reads nothing; its work commits, its done mark waits
    let ctx = a.rt.job_context();
    let job = ownhealth_core::jobs::claim(&ctx.pool, "core", &ctx.worker_id, Some(&kinds))
        .await?
        .ok_or_else(|| anyhow::anyhow!("no queued job"))?;
    assert_eq!(job.str("profile_id"), Some(alex.to_string().as_str()));
    let handler = ownhealth_core::jobs::handler_for("import.cgm_csv").ok_or_else(|| anyhow::anyhow!("no handler"))?;
    let out = handler(ctx.clone(), job.clone())
        .await
        .map_err(|e| anyhow::anyhow!(e.text()))?;
    // the export moves to Alex again in that window
    let (s, third) = a.post("alex", &path, Some(json!({"profile": "alex"}))).await?;
    assert_eq!(s, StatusCode::OK, "{third}");
    ownhealth_core::jobs::complete(&ctx.pool, &job, &ctx.worker_id, out.as_ref()).await?;
    ownhealth_core::jobs::drain(&ctx, "core", 5, Some(&kinds)).await?;
    let (owner, imported, held): (Option<uuid::Uuid>, bool, i64) = sqlx::query_as(
        "select profile_id, flags ? 'import', (select count(*) from wearable_sample s where s.document_id = d.id \
         and s.profile_id = d.profile_id) from document d where id = $1",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!((owner, imported, held), (Some(alex), true, 1), "{third}");
    assert!(third["job_id"].as_i64().is_some(), "{third}");
    Ok(())
}

/// A C-CDA document moved to another profile runs the C-CDA import again for that profile: the file
/// for someone else is held whole on Alex, and on Lucía (Isabella Jones in the sample) it brings her
/// problems in.
#[tokio::test]
async fn a_moved_ccda_document_runs_the_ccda_import_for_its_new_profile() -> R {
    let a = app().await?;
    ownhealth_ingest_structured::register();
    let kinds = ["import.ccda".to_string()];
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    sqlx::query("update profile set display_name = 'Isabella Jones', birth_date = '2005-05-01' where id = $1")
        .bind(lucia)
        .execute(&a.rt.pool)
        .await?;
    let path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/ccda/history-and-physical.xml");
    let xml = std::fs::read(&path)?;
    let (s, v) = a.upload("alex", &[("profile", "alex")], &[("hp.xml", &xml)]).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"][0]["kind"], "ccda", "{v}");
    let ctx = a.rt.job_context();
    ownhealth_core::jobs::drain(&ctx, "core", 5, Some(&kinds)).await?;
    let doc: uuid::Uuid = sqlx::query_scalar("select id from document where profile_id = $1 and filename = 'hp.xml'")
        .bind(alex)
        .fetch_one(&a.rt.pool)
        .await?;
    let conditions =
        |p: uuid::Uuid| format!("select count(*) from condition where profile_id = '{p}' and status = 'current'");
    assert_eq!(
        a.count(&conditions(alex)).await?,
        0,
        "another person's file is held whole"
    );
    let (s, moved) = a
        .post(
            "alex",
            &format!("/documents/{doc}/assign"),
            Some(json!({"profile": "lucia"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{moved}");
    let kind: String = sqlx::query_scalar("select kind from job where id = $1")
        .bind(moved["job_id"].as_i64().unwrap_or_default())
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(kind, "import.ccda");
    ownhealth_core::jobs::drain(&ctx, "core", 5, Some(&kinds)).await?;
    assert_eq!(a.count(&conditions(lucia)).await?, 2);
    assert_eq!(a.count(&conditions(alex)).await?, 0);
    Ok(())
}

/// T9 (round 4): a C-CDA document moved to another profile and then retracted before its queued
/// import runs is never imported: the job finds the document no longer active and writes nothing, as
/// the PDF import does.
#[tokio::test]
async fn a_moved_ccda_document_retracted_before_its_import_runs_writes_nothing() -> R {
    let a = app().await?;
    ownhealth_ingest_structured::register();
    let kinds = ["import.ccda".to_string()];
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    sqlx::query("update profile set display_name = 'Isabella Jones', birth_date = '2005-05-01' where id = $1")
        .bind(lucia)
        .execute(&a.rt.pool)
        .await?;
    let path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/ccda/history-and-physical.xml");
    let xml = std::fs::read(&path)?;
    let (s, v) = a.upload("alex", &[("profile", "alex")], &[("hp.xml", &xml)]).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ctx = a.rt.job_context();
    ownhealth_core::jobs::drain(&ctx, "core", 5, Some(&kinds)).await?;
    let doc: uuid::Uuid = sqlx::query_scalar("select id from document where profile_id = $1 and filename = 'hp.xml'")
        .bind(alex)
        .fetch_one(&a.rt.pool)
        .await?;
    let (s, moved) = a
        .post(
            "alex",
            &format!("/documents/{doc}/assign"),
            Some(json!({"profile": "lucia"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{moved}");
    let (s, r) = a
        .post(
            "alex",
            &format!("/documents/{doc}/retract"),
            Some(json!({"reason": "wrong file"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{r}");
    ownhealth_core::jobs::drain(&ctx, "core", 5, Some(&kinds)).await?;
    let result: Option<serde_json::Value> = sqlx::query_scalar("select result from job where id = $1")
        .bind(moved["job_id"].as_i64().unwrap_or_default())
        .fetch_one(&a.rt.pool)
        .await?;
    let result = result.unwrap_or_default();
    assert_eq!(result["reasons"]["not_assigned_or_retracted"], json!(1), "{result}");
    for table in [
        "condition",
        "allergy",
        "immunization",
        "medication_statement",
        "observation",
    ] {
        let n = a
            .count(&format!("select count(*) from {table} where profile_id = '{lucia}'"))
            .await?;
        assert_eq!(n, 0, "{table}");
    }
    let open = a
        .count(&format!(
            "select count(*) from review_item where document_id = '{doc}' and status = 'open'"
        ))
        .await?;
    assert_eq!(open, 0);
    Ok(())
}

async fn finished_wearable_job_read_is_audited(kind: &str) -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    let job: i64 = sqlx::query_scalar(
        "insert into job (kind, state, payload) values ($1, 'queued', \
         jsonb_build_object('profile_id', $2::text)) returning id",
    )
    .bind(kind)
    .bind(profile.to_string())
    .fetch_one(&a.rt.pool)
    .await?;
    let uri = format!("/jobs?ids={job}");
    let audit = "select count(*) from audit_event where tool = 'GET /api/jobs' and action = 'read'";
    let (status, body) = a.get("alex", &uri).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["jobs"][0]["result"].is_null(), "{body}");
    assert_eq!(a.count(audit).await?, 0, "polling an unfinished job");

    let result = json!({"accepted": 1, "queued": 0, "skipped": 0, "reasons": {}});
    sqlx::query("update job set state = 'done', result = $2 where id = $1")
        .bind(job)
        .bind(&result)
        .execute(&a.rt.pool)
        .await?;

    sqlx::query(
        "update profile_grant set categories = array_remove(categories, 'read:wearables') \
         where user_id = $1 and profile_id = $2",
    )
    .bind(a.family.user("sam"))
    .bind(profile)
    .execute(&a.rt.pool)
    .await?;
    let (status, body) = a.get("sam", &uri).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["jobs"][0]["id"], job, "{body}");
    assert!(body["jobs"][0]["result"].is_null(), "{body}");
    assert_eq!(a.count(audit).await?, 0, "polling a withheld result");

    let (status, body) = a.get("alex", &uri).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Alex may not open every file of the household (issue 682)
    assert_eq!(body["jobs"][0]["result"], json!({"total": 1, "reasons": {}}), "{body}");
    let rows: Vec<(uuid::Uuid, Option<uuid::Uuid>, i32, Vec<String>)> = sqlx::query_as(
        "select actor_id, profile_id, rows_out, resource_ids from audit_event \
         where tool = 'GET /api/jobs' and action = 'read'",
    )
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(rows, [(a.family.user("alex"), Some(profile), 1, vec![job.to_string()])]);
    Ok(())
}

#[tokio::test]
async fn a_finished_wearable_job_read_is_audited_for_fit() -> R {
    finished_wearable_job_read_is_audited("import.fit").await
}

#[tokio::test]
async fn a_finished_wearable_job_read_is_audited_for_gadgetbridge() -> R {
    finished_wearable_job_read_is_audited("import.gadgetbridge").await
}

#[tokio::test]
async fn a_finished_wearable_job_read_is_audited_for_cgm_csv() -> R {
    finished_wearable_job_read_is_audited("import.cgm_csv").await
}

#[tokio::test]
async fn a_finished_wearable_job_read_is_audited_for_garmin_zip() -> R {
    finished_wearable_job_read_is_audited("import.garmin_zip").await
}

#[tokio::test]
async fn a_finished_wearable_job_read_is_audited_for_strava_zip() -> R {
    finished_wearable_job_read_is_audited("import.strava_zip").await
}

#[tokio::test]
async fn a_finished_wearable_job_read_is_audited_for_fitbit_takeout() -> R {
    finished_wearable_job_read_is_audited("import.fitbit_takeout").await
}

/// CR2 (round 3): a jobs read that returns a finished C-CDA import's result (what it brought into the
/// record) writes one read audit row in the same transaction, as a DICOM import's does. A read while
/// the job has no result yet writes one too, because it shows the job's filename.
#[tokio::test]
async fn reading_a_finished_ccda_job_writes_one_audit_row() -> R {
    let a = app().await?;
    ownhealth_ingest_structured::register();
    let kinds = ["import.ccda".to_string()];
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/ccda/ccd-2.xml");
    let xml = std::fs::read(&path)?;
    let (s, v) = a.upload("alex", &[("profile", "alex")], &[("ccd.xml", &xml)]).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let job = v["items"][0]["job_id"]
        .as_i64()
        .ok_or_else(|| anyhow::anyhow!("no job: {v}"))?;
    let audits = "select count(*) from audit_event where tool = 'GET /api/jobs' and action = 'read'";
    let (s, body) = a.get("alex", &format!("/jobs?ids={job}")).await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["jobs"][0]["result"], serde_json::Value::Null, "{body}");
    assert_eq!(body["jobs"][0]["filename"], "ccd.xml", "{body}");
    assert_eq!(a.count(audits).await?, 1, "a poll that shows the filename");
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    let (s, body) = a.get("alex", &format!("/jobs?ids={job}")).await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body["jobs"][0]["result"]["document_id"].is_string(), "{body}");
    let rows: Vec<(uuid::Uuid, Option<uuid::Uuid>, Vec<String>)> = sqlx::query_as(
        "select actor_id, profile_id, resource_ids from audit_event where tool = 'GET /api/jobs' and action = 'read'",
    )
    .fetch_all(&a.rt.pool)
    .await?;
    let row = (
        a.family.user("alex"),
        Some(a.family.profile("alex")),
        vec![job.to_string()],
    );
    assert_eq!(rows, [row.clone(), row]);
    Ok(())
}

/// CR-JOBAUDIT: a jobs poll that shows only a job's filename or error, with no result yet, still
/// writes the request's read audit row, for a PDF job as for a wearables one. One row per profile names
/// every such job; a job that shows none of them is not named.
#[tokio::test]
async fn a_jobs_poll_that_shows_only_a_filename_or_an_error_writes_one_read_row() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let doc = alex_document(&a, "analitica_alex.pdf", None).await?.to_string();
    let mut ids = Vec::new();
    for (kind, payload, error) in [
        (
            "import.pdf",
            json!({"profile_id": alex.to_string(), "document_id": doc, "filename": "analitica_alex.pdf"}),
            None,
        ),
        (
            "import.pdf",
            json!({"profile_id": alex.to_string(), "document_id": doc}),
            Some("pdfium failed"),
        ),
        (
            "import.fit",
            json!({"profile_id": alex.to_string(), "filename": "run.fit"}),
            None,
        ),
        (
            "import.pdf",
            json!({"profile_id": alex.to_string(), "document_id": doc}),
            None,
        ),
    ] {
        let id: i64 = sqlx::query_scalar(
            "insert into job (kind, state, payload, last_error) values ($1, 'queued', $2, $3) returning id",
        )
        .bind(kind)
        .bind(payload)
        .bind(error)
        .fetch_one(&a.rt.pool)
        .await?;
        ids.push(id);
    }
    let poll = |ids: &[i64]| {
        format!(
            "/jobs?ids={}",
            ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
        )
    };
    // the last job shows no filename, error or result: polling it alone writes no row
    let (s, v) = a.get("alex", &poll(&ids[3..])).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["jobs"].as_array().map(Vec::len), Some(1), "{v}");
    assert_eq!(job_reads(&a, a.family.user("alex")).await?, []);
    let (s, v) = a.get("alex", &poll(&ids)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let jobs = v["jobs"].as_array().cloned().unwrap_or_default();
    assert_eq!(jobs.len(), 4, "{v}");
    assert!(jobs.iter().all(|j| j["result"].is_null()), "{v}");
    assert_eq!(jobs[1]["filename"], "run.fit", "{v}");
    assert_eq!(jobs[2]["last_error"], "pdfium failed", "{v}");
    assert_eq!(jobs[3]["filename"], "analitica_alex.pdf", "{v}");
    assert_eq!(
        job_reads(&a, a.family.user("alex")).await?,
        [(
            Some(alex),
            vec![ids[2].to_string(), ids[1].to_string(), ids[0].to_string()]
        )]
    );
    Ok(())
}
/// `profile` picks the jobs before the limit does, so the newer jobs of the household do not push out those of one
/// profile. It gives nobody a job, or a sign of one, that the list without it does not give them.
#[tokio::test]
async fn the_jobs_of_one_profile_are_picked_before_the_limit() -> R {
    let a = app().await?;
    let add = async |slug: &str, kind: &str, name: &str| -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(
            "insert into job (kind, state, payload) \
             values ($1, 'done', jsonb_build_object('profile_id', $2::text, 'filename', $3::text)) returning id",
        )
        .bind(kind)
        .bind(a.family.profile(slug).to_string())
        .bind(name)
        .fetch_one(&a.rt.pool)
        .await?)
    };
    let list = async |who: &str, uri: &str| -> anyhow::Result<Vec<i64>> {
        let (s, v) = a.get(who, uri).await?;
        assert_eq!(s, StatusCode::OK, "{who} {uri}: {v}");
        let jobs = v["jobs"].as_array().cloned().unwrap_or_default();
        Ok(jobs.iter().filter_map(|j| j["id"].as_i64()).collect())
    };
    let own = [
        add("alex", "import.fit", "first.fit").await?,
        add("alex", "import.fit", "second.fit").await?,
    ];
    let mut carmens = Vec::new();
    for n in 0..50 {
        carmens.push(add("carmen", "import.fit", &format!("carmen-{n}.fit")).await?);
    }
    // control: without the filter the newer jobs of Carmen take every place
    let all = list("alex", "/jobs").await?;
    assert_eq!(all.len(), 50);
    assert!(all.iter().all(|id| carmens.contains(id)), "{all:?}");
    assert_eq!(list("alex", "/jobs?profile=alex").await?, [own[1], own[0]]);
    assert_eq!(list("alex", "/jobs?profile=alex&limit=1").await?, [own[1]]);
    // an empty filter is none, and ids and profile both count
    assert_eq!(list("alex", "/jobs?profile=").await?, all);
    let both = format!("/jobs?profile=alex&ids={},{}", own[0], carmens[0]);
    assert_eq!(list("alex", &both).await?, [own[0]]);
    // the hold of a file takes no place here either
    add("alex", ownhealth_core::blobs::HOLD_JOB, "held.fit").await?;
    assert_eq!(list("alex", "/jobs?profile=alex&limit=1").await?, [own[1]]);

    // Sam has no grant on Carmen: her jobs and an unknown profile answer alike, and so does their audit
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("carmen"))
        .execute(&a.rt.pool)
        .await?;
    let sam = a.family.user("sam");
    let hidden = a.get("sam", "/jobs?profile=carmen").await?;
    assert_eq!(hidden, (StatusCode::OK, json!({"jobs": []})));
    assert_eq!(a.get("sam", "/jobs?profile=nobody").await?, hidden);
    assert_eq!(job_reads(&a, sam).await?, [(None, Vec::new()), (None, Vec::new())]);
    let one = format!("/jobs?profile=carmen&ids={}", carmens[0]);
    assert_eq!(list("sam", &one).await?, Vec::<i64>::new());
    assert_eq!(list("sam", "/jobs?profile=alex").await?, [own[1], own[0]]);
    Ok(())
}

/// A document can move to a profile whose documents the reader may not open. The job stays with the profile it was
/// started on, and the filter does not tell where the document went.
#[tokio::test]
async fn the_profile_filter_does_not_tell_where_a_document_went() -> R {
    let a = app().await?;
    let doc = alex_document(&a, "moved.pdf", None).await?;
    let job: i64 = sqlx::query_scalar(
        "insert into job (kind, state, payload) \
         values ('import.pdf', 'done', jsonb_build_object('profile_id', $1::text, 'document_id', $2::text)) returning id",
    )
    .bind(a.family.profile("alex").to_string())
    .bind(doc.to_string())
    .fetch_one(&a.rt.pool)
    .await?;
    sqlx::query("update document set profile_id = $2 where id = $1")
        .bind(doc)
        .bind(a.family.profile("lucia"))
        .execute(&a.rt.pool)
        .await?;
    let narrowed = sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("lucia"))
        .bind(["read:summary"])
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(narrowed.rows_affected(), 1);
    let (_, there) = a.get("sam", "/jobs?profile=lucia").await?;
    assert_eq!(there, json!({"jobs": []}));
    let (_, here) = a.get("sam", "/jobs?profile=alex").await?;
    assert_eq!(here["jobs"][0]["id"], json!(job), "{here}");
    assert_eq!(here["jobs"][0]["document_id"], json!(null), "{here}");
    Ok(())
}

#[tokio::test]
async fn round_5_job_reads_are_audited_by_profile() -> R {
    let a = app().await?;
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(["read:summary", "read:records"])
        .execute(&a.rt.pool)
        .await?;
    let mut ids = Vec::new();
    for (slug, kind) in [
        ("alex", ownhealth_imaging::import::JOB),
        ("lucia", ownhealth_ingest_structured::ccda::JOB),
        ("alex", ownhealth_imaging::import::JOB),
    ] {
        let id: i64 = sqlx::query_scalar(
            "insert into job (kind, state, payload, result) values ($1, 'done',              jsonb_build_object('profile_id', $2::text), '{\"accepted\": 1}') returning id",
        )
        .bind(kind)
        .bind(a.family.profile(slug).to_string())
        .fetch_one(&a.rt.pool)
        .await?;
        ids.push(id);
    }
    let (status, response) = a
        .get("sam", &format!("/jobs?ids={},{},{}", ids[0], ids[1], ids[2]))
        .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    let jobs = response["jobs"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("no jobs: {response}"))?;
    assert_eq!(jobs.len(), 3, "{response}");
    assert!(jobs.iter().all(|j| !j["result"].is_null()), "{response}");

    for (slug, expected_ids) in [("alex", vec![ids[2], ids[0]]), ("lucia", vec![ids[1]])] {
        let (status, log) = a.get("alex", &format!("/audit?profile={slug}")).await?;
        assert_eq!(status, StatusCode::OK, "{log}");
        let rows: Vec<_> = log["items"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("no audit items: {log}"))?
            .iter()
            .filter(|r| r["tool"] == "GET /api/jobs")
            .collect();
        assert_eq!(rows.len(), 1, "{slug}: {log}");
        assert_eq!(rows[0]["actor"], "Sam Rivera");
        assert_eq!(rows[0]["rows_out"], expected_ids.len());
        assert_eq!(
            rows[0]["resource_ids"],
            json!(expected_ids.iter().map(i64::to_string).collect::<Vec<_>>())
        );

        for reader in ["alex", "sam"] {
            let (status, who) = a.get(reader, &format!("/audit/who?profile={slug}")).await?;
            assert_eq!(status, StatusCode::OK, "{who}");
            let event = &who["items"][0];
            assert_eq!(event["actor"], "Sam Rivera", "{reader} on {slug}: {who}");
            assert_eq!(event["events"], 1, "{reader} on {slug}: {who}");
        }
    }

    let (status, response) = a.get("sam", "/jobs?ids=0").await?;
    assert_eq!((status, response["jobs"].clone()), (StatusCode::OK, json!([])));
    let (status, log) = a.get("sam", "/audit").await?;
    assert_eq!(status, StatusCode::OK, "{log}");
    let row = &log["items"][0];
    assert_eq!(row["tool"], "GET /api/jobs");
    assert_eq!(row["profile"], serde_json::Value::Null);
    assert_eq!(row["rows_out"], 0);
    assert_eq!(row["resource_ids"], json!([]));
    Ok(())
}

#[tokio::test]
async fn round_5_copied_narrative_keeps_its_source_section_security() -> R {
    let a = app().await?;
    ownhealth_ingest_structured::register();
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(["read:summary", "read:labs"])
        .execute(&a.rt.pool)
        .await?;
    let results = [
        (
            "13457-7",
            r##"<value xsi:type="ST"><reference value="#result"/></value>"##,
        ),
        (
            "2085-9",
            r##"<value xsi:type="PQ" value="51" unit="mg/dL"/>
            <referenceRange><observationRange><text><reference value="#range"/></text></observationRange></referenceRange>"##,
        ),
        ("2345-7", r#"<value xsi:type="PQ" value="92" unit="mg/dL"/>"#),
    ];
    let components: String = results
        .iter()
        .map(|(code, value)| {
            format!(
                r#"<component><observation classCode="OBS" moodCode="EVN">
             <id root="1.2.3" extension="{code}"/><code code="{code}" codeSystem="2.16.840.1.113883.6.1"/>
             <statusCode code="completed"/><effectiveTime value="20240101"/>{value}
           </observation></component>"#
            )
        })
        .collect();
    let xml = format!(
        r#"<ClinicalDocument xmlns="urn:hl7-org:v3" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
          <recordTarget><patientRole><patient><name><given>Alex</given><family>Rivera</family></name>
            <birthTime value="19790514"/></patient></patientRole></recordTarget>
          <component><structuredBody>
            <component><section><templateId root="2.16.840.1.113883.10.20.22.2.3.1"/><title>Results</title>
              <entry><organizer classCode="BATTERY" moodCode="EVN"><id root="1.2.3" extension="lab"/>
                <confidentialityCode code="M" codeSystem="2.16.840.1.113883.5.25"/>
                <statusCode code="completed"/>{components}
              </organizer></entry>
            </section></component>
            <component><section><confidentialityCode code="R" codeSystem="2.16.840.1.113883.5.25"/>
              <entry><observation><templateId root="2.16.840.1.113883.3.3445.1"/>
                <value code="PSY" codeSystem="2.16.840.1.113883.5.4"/></observation></entry>
              <component><section><text><content ID="result">Reviewed separately</content>
                <content ID="range">Use the clinic interval</content></text>
              </section></component>
            </section></component>
          </structuredBody></component></ClinicalDocument>"#
    );
    let (status, upload) = a
        .upload("alex", &[("profile", "alex")], &[("notes.xml", xml.as_bytes())])
        .await?;
    assert_eq!(status, StatusCode::OK, "{upload}");
    let kinds = [ownhealth_ingest_structured::ccda::JOB.to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;

    // Free-text LDL and an unparsed HDL range can require confirmation before they become facts.
    let review_ids: Vec<uuid::Uuid> = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and kind = 'candidate_row' and status = 'open'",
    )
    .bind(a.family.profile("alex"))
    .fetch_all(&a.rt.pool)
    .await?;
    for id in review_ids {
        let (status, accepted) = a.post("alex", &format!("/review/{id}/accept"), Some(json!({}))).await?;
        assert_eq!(status, StatusCode::OK, "{accepted}");
    }

    let route = "/profiles/alex/observations?category=laboratory";
    let (status, owner) = a.get("alex", route).await?;
    assert_eq!(status, StatusCode::OK, "{owner}");
    let owner_rows = owner["items"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("no observations: {owner}"))?;
    assert_eq!(owner_rows.len(), 3, "{owner}");
    assert!(
        owner_rows
            .iter()
            .any(|o| o["loinc"] == "13457-7" && o["printed"]["value"] == "Reviewed separately"),
        "{owner}"
    );
    assert!(
        owner_rows
            .iter()
            .any(|o| o["loinc"] == "2085-9" && o["printed"]["range"] == "Use the clinic interval"),
        "{owner}"
    );

    let (status, reader) = a.get("sam", route).await?;
    assert_eq!(status, StatusCode::OK, "{reader}");
    let reader_codes: Vec<_> = reader["items"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("no observations: {reader}"))?
        .iter()
        .map(|o| &o["loinc"])
        .collect();
    assert_eq!(reader_codes, [&json!("2345-7")], "{reader}");

    let converted = ownhealth_ingest_structured::ccda::convert(xml.as_bytes())?;
    let security_codes: Vec<Vec<&str>> = converted
        .entries
        .iter()
        .filter(|e| e.resource["resourceType"] == "Observation")
        .map(|e| {
            e.resource["meta"]["security"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| l["code"].as_str())
                .collect()
        })
        .collect();
    assert_eq!(
        security_codes,
        [vec!["M", "R", "PSY"], vec!["M", "R", "PSY"], vec!["M"]]
    );
    Ok(())
}

/// A move reimports the stored readings under the new owner.
#[tokio::test]
async fn a_moved_export_takes_its_readings_to_the_new_profile() -> R {
    for (kind, bytes) in [
        (
            "import.garmin_zip",
            include_bytes!("../../../../fixtures/garmin/lucia-history.zip").as_slice(),
        ),
        (
            "import.strava_zip",
            include_bytes!("../../../../fixtures/strava/lucia-history.zip").as_slice(),
        ),
        (
            "import.fitbit_takeout",
            include_bytes!("../../../../fixtures/fitbit/legacy.zip").as_slice(),
        ),
    ] {
        assert_export_moves(kind, bytes).await?;
    }
    Ok(())
}

async fn assert_export_moves(kind: &str, bytes: &[u8]) -> R {
    let a = app().await?;
    ownhealth_devices::register();
    ownhealth_ingest_pdf::register();
    let kinds = [kind.to_string(), "import.pdf".to_string()];
    let (s, v) = a
        .upload("alex", &[("profile", "alex")], &[("lucia-history.zip", bytes)])
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ctx = a.rt.job_context();
    ownhealth_core::jobs::drain(&ctx, "core", 10, Some(&kinds)).await?;
    let job = v["items"][0]["job_id"].as_i64().expect("job");
    let result: Option<serde_json::Value> = sqlx::query_scalar("select result from job where id = $1")
        .bind(job)
        .fetch_one(&a.rt.pool)
        .await?;
    let doc = result.expect("result")["document_id"]
        .as_str()
        .expect("document")
        .to_string();
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    let count = |p: uuid::Uuid| {
        let pool = a.rt.pool.clone();
        async move {
            anyhow::Ok(
                sqlx::query_scalar::<_, i64>("select count(*) from wearable_sample where profile_id = $1")
                    .bind(p)
                    .fetch_one(&pool)
                    .await?,
            )
        }
    };
    let held = count(alex).await?;
    assert!(held > 0);
    let (s, moved) = a
        .post(
            "alex",
            &format!("/documents/{doc}/assign"),
            Some(json!({"profile": "lucia"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{moved}");
    ownhealth_core::jobs::drain(&ctx, "core", 10, Some(&kinds)).await?;
    assert_eq!((count(alex).await?, count(lucia).await?), (0, held));
    let items: i64 = sqlx::query_scalar("select count(*) from review_item where profile_id = $1")
        .bind(lucia)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(items, 0);
    Ok(())
}

#[tokio::test]
async fn export_retract_replay_and_move_wait_for_the_profile_export_lock() -> R {
    for (kind, flag, bytes) in [
        (
            "import.garmin_zip",
            "garmin",
            include_bytes!("../../../../fixtures/garmin/lucia-history.zip").as_slice(),
        ),
        (
            "import.strava_zip",
            "strava",
            include_bytes!("../../../../fixtures/strava/lucia-history.zip").as_slice(),
        ),
        (
            "import.fitbit_takeout",
            "fitbit_takeout",
            include_bytes!("../../../../fixtures/fitbit/legacy.zip").as_slice(),
        ),
    ] {
        assert_export_operations_wait_for_the_lock(kind, flag, bytes).await?;
    }
    Ok(())
}

async fn assert_export_operations_wait_for_the_lock(kind: &str, flag: &str, bytes: &[u8]) -> R {
    use ownhealth_core::jobs::{Job, handler_for};
    use ownhealth_ingest_structured::retract::lock_exports;
    use std::time::Duration;

    let a = app().await?;
    ownhealth_devices::register();
    let alex = a.family.profile("alex");
    let (status, out) = a
        .upload("alex", &[("profile", "alex")], &[("history.zip", bytes)])
        .await?;
    assert_eq!(status, StatusCode::OK, "{out}");
    let ctx = a.rt.job_context();
    ownhealth_core::jobs::drain(&ctx, "core", 10, Some(&[kind.into()])).await?;
    let doc: uuid::Uuid = sqlx::query_scalar("select id from document where filename = 'history.jsonl'")
        .fetch_one(&ctx.pool)
        .await?;
    let mut barrier = ctx.pool.begin().await?;
    lock_exports(&mut barrier, alex, flag).await?;
    let probe = async {
        for _ in 0..100 {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity where datname = current_database()                  and wait_event_type = 'Lock' and wait_event = 'advisory' and query like '%pg_advisory_xact_lock%'",
            ).fetch_one(&ctx.pool).await?;
            if waiting == 3 {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::bail!("retract, replay and move did not all wait for the {flag} lock")
    };
    let retract = format!("/documents/{doc}/retract");
    let assign = format!("/documents/{doc}/assign");
    let job = Job {
        id: 0,
        queue: "core".into(),
        kind: kind.into(),
        payload: json!({"document_id": doc, "profile_id": alex}),
        attempts: 1,
        max_attempts: 1,
        dedupe_key: None,
    };
    let handler = handler_for(kind).expect("export handler");
    let work = async {
        tokio::join!(
            a.post("alex", &retract, Some(json!({"reason": "old export"}))),
            handler(ctx.clone(), job),
            a.post("alex", &assign, Some(json!({"profile": "lucia"}))),
        )
    };
    tokio::pin!(work);
    tokio::select! {
        settled = &mut work => anyhow::bail!("{kind} operations finished while the lock was held: {settled:?}"),
        waited = probe => waited?,
    }
    sqlx::query("select 1 from document where id = $1 for update nowait")
        .bind(doc)
        .execute(&mut *barrier)
        .await?;
    barrier.rollback().await?;
    let (retracted, replay, moved) = work.await;
    assert!(!retracted?.0.is_server_error());
    assert!(!moved?.0.is_server_error());
    replay?;
    Ok(())
}

#[tokio::test]
async fn a_failed_fitbit_export_still_lists_omissions_to_people_with_read_wearables() -> R {
    use std::io::{Cursor, Write};

    let a = app().await?;
    ownhealth_devices::register();
    let member = "Takeout/Fitbit/Global Export Data/heart_rate-2024-07-04.json";
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    archive.start_file(member, zip::write::SimpleFileOptions::default())?;
    archive.write_all(b"[]")?;
    let bytes = archive.finish()?.into_inner();
    let (status, upload) = a
        .upload("alex", &[("profile", "alex")], &[("empty.zip", &bytes)])
        .await?;
    assert_eq!(status, StatusCode::OK, "{upload}");
    let job = upload["items"][0]["job_id"]
        .as_i64()
        .ok_or_else(|| anyhow::anyhow!("no job: {upload}"))?;
    let kinds = [ownhealth_devices::takeout_fitbit::JOB.to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 1, Some(&kinds)).await?;
    let uri = format!("/jobs?ids={job}");
    let (status, listed) = a.get("alex", &uri).await?;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let failed = &listed["jobs"][0];
    assert_eq!(failed["state"], "dead", "{failed}");
    assert_eq!(failed["last_error"], "PermanentJobError: fitbit_takeout_no_readings");
    assert_eq!(
        failed["result"]["fitbit_takeout"],
        json!({
            "files_imported": 0,
            "not_imported": [{"member": member, "reason": "no_readings"}],
            "rows_left_out": 0,
            "values_rejected": 0,
        }),
        "{failed}"
    );
    assert!(failed["result"].get("document_id").is_none());

    let alex = a.family.profile("alex");
    let sam = a.family.profile("sam");
    sqlx::query(
        "update profile_grant set categories = array_remove(categories, 'read:wearables') \
         where user_id = (select user_id from profile where id = $1) and profile_id = $2",
    )
    .bind(sam)
    .bind(alex)
    .execute(&a.rt.pool)
    .await?;
    let (status, restricted) = a.get("sam", &uri).await?;
    assert_eq!(status, StatusCode::OK, "{restricted}");
    assert_eq!(restricted["jobs"][0]["state"], "dead", "{restricted}");
    assert!(restricted["jobs"][0]["result"].is_null(), "{restricted}");
    Ok(())
}

/// A document of Alex's with this filename and type (None: read with read:records).
async fn alex_document(a: &App, filename: &str, doc_type: Option<&str>) -> anyhow::Result<uuid::Uuid> {
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type) \
         values ($1, $2, decode($3, 'hex'), $4, 'application/pdf', 3, $5) returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .bind(ownhealth_core::ids::token_hex(32))
    .bind(filename)
    .bind(doc_type)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// A finished job of `kind` on Alex's profile for document `doc`, as its import leaves it: the
/// filename in its payload, a result and an earlier attempt's error. A PDF job names its document in
/// its payload, a structured import in its result.
async fn finished_document_job(a: &App, kind: &str, doc: uuid::Uuid) -> anyhow::Result<i64> {
    let alex = a.family.profile("alex").to_string();
    let (payload, result) = if kind == "import.pdf" {
        (
            json!({"profile_id": alex, "document_id": doc.to_string(), "filename": "analitica_alex.pdf"}),
            json!({"accepted": 3, "queued": 32, "skipped": 0, "reasons": {}}),
        )
    } else {
        (
            json!({"profile_id": alex, "filename": "analitica_alex.pdf"}),
            json!({"document_id": doc.to_string(), "accepted": 3, "queued": 32, "skipped": 0, "reasons": {}}),
        )
    };
    Ok(sqlx::query_scalar(
        "insert into job (kind, state, payload, result, last_error) values ($1, 'done', $2, $3, 'prior retry error') \
         returning id",
    )
    .bind(kind)
    .bind(payload)
    .bind(result)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// (result shown, filename shown, error shown) of each job `who` polls, in order.
async fn job_fields(a: &App, who: &str, ids: &[i64]) -> anyhow::Result<Vec<(bool, bool, bool)>> {
    let uri = format!(
        "/jobs?ids={}",
        ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
    );
    let (s, v) = a.get(who, &uri).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let jobs = v["jobs"].as_array().cloned().unwrap_or_default();
    assert_eq!(jobs.len(), ids.len(), "{who}: {v}");
    Ok(jobs
        .iter()
        .map(|j| {
            (
                !j["result"].is_null(),
                !j["filename"].is_null(),
                !j["last_error"].is_null(),
            )
        })
        .collect())
}

/// L-PDFJOB: a PDF job's filename names its document, its error can quote it, and its result is the
/// import summary the document keeps, whose counts take in items the review list hides. So the filename
/// and the error need the scope the document needs (read:labs for a lab report), and the result
/// read:sensitive too, as for a structured import. A job whose document is gone shows none of them.
#[tokio::test]
async fn a_pdf_job_shows_what_its_document_shows_the_reader() -> R {
    let a = app().await?;
    let doc = alex_document(&a, "analitica_alex.pdf", Some("lab_report")).await?;
    let job = finished_document_job(&a, "import.pdf", doc).await?;
    let sam_on_alex = |categories: &'static [&'static str]| {
        let pool = a.rt.pool.clone();
        let (sam, alex) = (a.family.user("sam"), a.family.profile("alex"));
        async move {
            sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
                .bind(sam)
                .bind(alex)
                .bind(categories)
                .execute(&pool)
                .await?;
            anyhow::Ok(())
        }
    };
    assert_eq!(job_fields(&a, "alex", &[job]).await?, [(true, true, true)], "the owner");
    for (grant, expected) in [
        (&["read:summary", "read:records"][..], (false, false, false)),
        (&["read:summary", "read:labs"][..], (false, true, true)),
        (&["read:summary", "read:labs", "read:sensitive"][..], (true, true, true)),
    ] {
        sam_on_alex(grant).await?;
        assert_eq!(job_fields(&a, "sam", &[job]).await?, [expected], "{grant:?}");
    }
    // a job with no document, or whose document is gone, fails closed
    let orphan: i64 = sqlx::query_scalar(
        "insert into job (kind, state, payload, result, last_error) values ('import.pdf', 'done', \
         jsonb_build_object('profile_id', $1::text, 'document_id', $2::text, 'filename', 'x.pdf'), '{}', 'boom') \
         returning id",
    )
    .bind(a.family.profile("alex").to_string())
    .bind(uuid::Uuid::new_v4().to_string())
    .fetch_one(&a.rt.pool)
    .await?;
    let bare: i64 = sqlx::query_scalar(
        "insert into job (kind, state, payload, result, last_error) values ('import.pdf', 'done', \
         jsonb_build_object('profile_id', $1::text, 'filename', 'y.pdf'), '{}', 'boom') returning id",
    )
    .bind(a.family.profile("alex").to_string())
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(
        job_fields(&a, "alex", &[orphan, bare]).await?,
        [(false, false, false), (false, false, false)]
    );
    Ok(())
}

/// CR-JOBDOCPROFILE: a moved document takes its job's filename, error and result with it. Once a
/// document moves from Alex to Carmen, Sam, who reads Alex but not Carmen, gets none of them, for a
/// PDF job and for every structured import alike. Alex, Carmen's caregiver (no read:sensitive), gets
/// the filename and the error, and his read row names Carmen's profile, where the document is now.
#[tokio::test]
async fn a_document_import_job_follows_the_profile_its_document_is_on_now() -> R {
    let a = app().await?;
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(["read:summary", "read:records", "read:sensitive"])
        .execute(&a.rt.pool)
        .await?;
    let mut ids = Vec::new();
    let mut docs = Vec::new();
    for kind in ["import.pdf", "import.ccda", "import.fhir_bundle", "import.apple_health"] {
        let doc = alex_document(&a, "analitica_alex.pdf", None).await?;
        ids.push(finished_document_job(&a, kind, doc).await?);
        docs.push(doc);
    }
    let all = [(true, true, true); 4];
    assert_eq!(job_fields(&a, "sam", &ids).await?, all, "before the move");
    sqlx::query("update document set profile_id = $1 where id = any($2)")
        .bind(a.family.profile("carmen"))
        .bind(&docs)
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(
        job_fields(&a, "sam", &ids).await?,
        [(false, false, false); 4],
        "a reader of Alex only"
    );
    assert_eq!(
        job_fields(&a, "alex", &ids).await?,
        [(false, true, true); 4],
        "Carmen's caregiver"
    );
    let newest_first: Vec<String> = ids.iter().rev().map(i64::to_string).collect();
    assert_eq!(
        job_reads(&a, a.family.user("alex")).await?,
        [(Some(a.family.profile("carmen")), newest_first)]
    );
    // the reader of Alex only does not get the document either, as GET /api/review hides a failed
    // job's document (polled last: each poll by Alex writes another read row)
    let named = |who: &'static str| {
        let (a, ids) = (&a, &ids);
        async move {
            let uri = format!(
                "/jobs?ids={}",
                ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
            );
            let (s, v) = a.get(who, &uri).await?;
            assert_eq!(s, StatusCode::OK, "{v}");
            anyhow::Ok(
                v["jobs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|j| !j["document_id"].is_null())
                    .count(),
            )
        }
    };
    assert_eq!(named("sam").await?, 0, "a reader of Alex only");
    // the PDF job names its document in its payload; a structured job only in its result
    assert_eq!(named("alex").await?, 1, "Carmen's caregiver");
    Ok(())
}

async fn transfer_token(a: &App) -> anyhow::Result<uuid::Uuid> {
    Ok(new_transfer_token(a).await?.id)
}

async fn new_transfer_token(a: &App) -> anyhow::Result<ownhealth_auth::tokens::NewToken> {
    let mut conn = a.rt.pool.acquire().await?;
    Ok(ownhealth_auth::tokens::create_token(
        &mut conn,
        &ownhealth_auth::tokens::TokenIn {
            user_id: a.family.user("alex"),
            label: "Synthetic inbox token",
            profile_ids: vec![a.family.profile("alex")],
            scopes: vec!["write:propose".into(), "read:labs".into()],
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?)
}

#[tokio::test]
async fn reviewed_transfer_stages_privately_and_discards_through_the_review_queue() -> R {
    use ownhealth_core::documents::import_transfer::{
        BeginImport, ImportKind, TransferAccess, TransferError, TransferStatus, append, begin, queue, status,
    };
    use sha2::{Digest, Sha256};

    let a = app().await?;
    let token_id = transfer_token(&a).await?;
    let other_token_id = transfer_token(&a).await?;
    let profile = a.family.profile("alex");
    let mut bytes = glucose_pdf("LN-TRANSFER");
    let marker = b"synthetic-staged-upload-bytes";
    bytes.extend_from_slice(marker);
    bytes.resize(100_000, b' ');
    let digest = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let filename = "synthetic-reserved-lab-report.pdf";
    let mut tx = a.rt.pool.begin().await?;
    let access = TransferAccess::for_token(&mut tx, token_id, profile).await?;
    let other = TransferAccess::for_token(&mut tx, other_token_id, profile).await?;
    let transfer = begin(
        &mut tx,
        &a.rt.blobs,
        &access,
        BeginImport {
            kind: ImportKind::Document,
            filename,
            bytes: bytes.len() as i64,
            sha256: &digest,
            timezone: None,
        },
    )
    .await?;
    let id = transfer.upload_id;
    assert!(matches!(status(&mut tx, &other, id).await, Err(TransferError::Unknown)));
    assert!(matches!(
        queue(&mut tx, &a.rt.blobs, &access, id).await,
        Err(TransferError::Incomplete)
    ));
    assert!(matches!(
        append(&mut tx, &a.rt.blobs, &access, id, 1, &bytes[..1]).await,
        Err(TransferError::Offset(0))
    ));
    let offset = 28_321;
    let progress = append(&mut tx, &a.rt.blobs, &access, id, 0, &bytes[..offset]).await?;
    assert_eq!(progress.next_offset, offset as i64);
    assert!(!progress.complete);
    assert!(
        append(&mut tx, &a.rt.blobs, &access, id, offset as i64, &bytes[offset..])
            .await?
            .complete
    );
    let (metadata, chunk): (Vec<u8>, Vec<u8>) = sqlx::query_as(
        "select t.metadata, c.ciphertext from import_transfer t join import_transfer_chunk c on c.transfer_id = t.id
         where t.id = $1 and c.byte_offset = 0",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    assert!(!metadata.windows(filename.len()).any(|w| w == filename.as_bytes()));
    assert!(!chunk.windows(5).any(|w| w == b"%PDF-"));

    let queued = queue(&mut tx, &a.rt.blobs, &access, id).await?;
    assert_eq!(
        status(&mut tx, &access, id).await?,
        TransferStatus::QueuedForReview {
            proposal_id: queued.proposal_id
        }
    );
    assert!(matches!(
        queue(&mut tx, &a.rt.blobs, &access, id).await,
        Err(TransferError::Submitted)
    ));
    tx.commit().await?;
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert_eq!(a.count("select count(*) from job where kind like 'import.%'").await?, 0);
    assert_eq!(a.count("select count(*) from observation").await?, 0);

    let (code, _, body) = a
        .send_raw(
            Request::post("/profiles/alex/export")
                .header(header::COOKIE, a.cookie("alex").await?)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"fmt":"zip"}"#))?,
        )
        .await?;
    assert_eq!(code, StatusCode::OK);
    let entries = ownhealth_auth::testing::unzip(&body)?;
    let manifest: serde_json::Value = serde_json::from_slice(&entries["export-manifest.json"])?;
    for table in ["ownhealth/import_transfer", "ownhealth/import_transfer_chunk"] {
        assert!(manifest["counts"].get(table).is_none(), "{table}");
        assert!(!entries.contains_key(&format!("{table}.ndjson")), "{table}");
    }
    assert!(!entries.keys().any(|path| path.starts_with("files/")));
    assert!(entries["fhir/DocumentReference.ndjson"].is_empty());
    for contents in entries.values() {
        assert!(!contents.windows(marker.len()).any(|window| window == marker));
        assert!(
            !contents
                .windows(filename.len())
                .any(|window| window == filename.as_bytes())
        );
    }
    assert_eq!(manifest["counts"]["ownhealth/review_item"], 1);

    let review = format!("/review/{}", queued.proposal_id);
    let details = format!("/imports/review/{}", queued.proposal_id);
    let (code, item) = a.get("alex", &review).await?;
    assert_eq!(code, StatusCode::OK, "{item}");
    assert_eq!(item["kind"], "mcp_change");
    assert_eq!(item["payload"]["draft"]["record_kind"], "inbox_import");
    assert!(!item.to_string().contains(filename));
    let (code, headers, body) = a
        .send_raw(
            Request::get(&details)
                .header(header::COOKIE, a.cookie("alex").await?)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    let value: serde_json::Value = serde_json::from_slice(&body)?;

    assert_eq!(value["filename"]["trust"], "untrusted_text");
    assert_eq!(value["filename"]["text"], filename);
    assert_eq!(value["bytes"], json!(bytes.len()));
    let (code, _) = a.get("sam", &details).await?;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let (code, rejected) = a
        .post(
            "alex",
            &format!("{review}/reject"),
            Some(json!({"reason": "Synthetic discard"})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{rejected}");
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 0);
    let (code, reopened) = a.post("alex", &format!("{review}/reopen"), None).await?;
    assert_eq!(code, StatusCode::CONFLICT, "{reopened}");
    assert!(reopened.to_string().contains("discarded"), "{reopened}");
    let mut tx = a.rt.pool.begin().await?;
    let access = TransferAccess::for_token(&mut tx, token_id, profile).await?;
    assert_eq!(
        status(&mut tx, &access, id).await?,
        TransferStatus::Rejected {
            proposal_id: queued.proposal_id
        }
    );
    tx.commit().await?;
    assert_eq!(a.get("alex", &details).await?.0, StatusCode::NOT_FOUND);
    assert_eq!(
        a.count("select count(*) from audit_event where args_summary like '%synthetic-reserved%'")
            .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn reviewed_transfer_rejects_checksum_kind_and_expiry_before_queueing() -> R {
    use ownhealth_core::documents::import_transfer::{
        BeginImport, ImportKind, TRANSFERS_PER_TOKEN, TransferAccess, TransferError, append, begin, queue, status,
    };
    use sha2::{Digest, Sha256};

    let a = app().await?;
    let profile = a.family.profile("alex");
    let token = transfer_token(&a).await?;
    let mut tx = a.rt.pool.begin().await?;
    let access = TransferAccess::for_token(&mut tx, token, profile).await?;
    let text = b"SQLite format 3\0synthetic device export";
    let digest = Sha256::digest(text)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let expected = "a".repeat(64);
    let input = |sha256| BeginImport {
        kind: ImportKind::Document,
        filename: "synthetic.txt",
        bytes: text.len() as i64,
        sha256,
        timezone: None,
    };
    let first = begin(&mut tx, &a.rt.blobs, &access, input(&expected)).await?.upload_id;
    let second = begin(&mut tx, &a.rt.blobs, &access, input(&digest)).await?.upload_id;
    append(&mut tx, &a.rt.blobs, &access, first, 0, text).await?;
    append(&mut tx, &a.rt.blobs, &access, second, 0, text).await?;
    assert!(matches!(
        queue(&mut tx, &a.rt.blobs, &access, first).await,
        Err(TransferError::Checksum)
    ));
    assert!(matches!(
        queue(&mut tx, &a.rt.blobs, &access, second).await,
        Err(TransferError::Unsupported)
    ));
    for _ in 2..TRANSFERS_PER_TOKEN {
        begin(&mut tx, &a.rt.blobs, &access, input(&digest)).await?;
    }
    assert!(matches!(
        begin(&mut tx, &a.rt.blobs, &access, input(&digest)).await,
        Err(TransferError::Quota)
    ));
    assert!(matches!(
        begin(
            &mut tx,
            &a.rt.blobs,
            &access,
            BeginImport {
                kind: ImportKind::Genome,
                ..input(&digest)
            }
        )
        .await,
        Err(TransferError::Core(ownhealth_core::Error::AccessDenied { .. }))
    ));
    sqlx::query("update import_transfer set expires_at = '2000-01-01T00:00:00Z' where id = $1")
        .bind(first)
        .execute(&mut *tx)
        .await?;
    assert!(matches!(
        status(&mut tx, &access, first).await,
        Err(TransferError::Expired)
    ));
    begin(&mut tx, &a.rt.blobs, &access, input(&digest)).await?;
    let expired_chunks: i64 = sqlx::query_scalar("select count(*) from import_transfer_chunk where transfer_id = $1")
        .bind(first)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(expired_chunks, 0);
    tx.commit().await?;
    assert_eq!(a.count("select count(*) from review_item").await?, 0);
    Ok(())
}

fn transfer_digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn stage_document(
    a: &App,
    token: uuid::Uuid,
    filename: &str,
    bytes: &[u8],
) -> anyhow::Result<ownhealth_core::documents::import_transfer::QueuedImport> {
    use ownhealth_core::documents::import_transfer::{BeginImport, ImportKind, TransferAccess, append, begin, queue};
    let sha = transfer_digest(bytes);
    let mut tx = a.rt.pool.begin().await?;
    let access = TransferAccess::for_token(&mut tx, token, a.family.profile("alex")).await?;
    let staged = begin(
        &mut tx,
        &a.rt.blobs,
        &access,
        BeginImport {
            kind: ImportKind::Document,
            filename,
            bytes: bytes.len() as i64,
            sha256: &sha,
            timezone: None,
        },
    )
    .await?;
    append(&mut tx, &a.rt.blobs, &access, staged.upload_id, 0, bytes).await?;
    let queued = queue(&mut tx, &a.rt.blobs, &access, staged.upload_id).await?;
    tx.commit().await?;
    Ok(queued)
}

/// The backend that waits for a lock `blocker` holds, and the statement it waits with.
async fn transfer_lock_waiter(pool: &sqlx::PgPool, blocker: i32) -> anyhow::Result<(i32, String)> {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let waiter: Option<i32> = sqlx::query_scalar(
                "select pid from pg_stat_activity where datname = current_database()
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_optional(pool)
            .await?;
            // Read the text after the wait was seen: one read of both can pair the wait with the
            // statement before it, because PostgreSQL copies the text first.
            if let Some(waiter) = waiter
                && let Some(query) =
                    sqlx::query_scalar::<_, String>("select query from pg_stat_activity where pid = $1")
                        .bind(waiter)
                        .fetch_optional(pool)
                        .await?
            {
                return Ok::<_, sqlx::Error>((waiter, query));
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    })
    .await?
    .map_err(Into::into)
}

/// Roll the gate back unless the race already did. A race that stops early, on a failed check, must
/// still let the requests the gate holds go on, or the test waits for them forever instead of failing.
async fn open_gate(gate: &mut Option<sqlx::Transaction<'_, sqlx::Postgres>>) -> anyhow::Result<()> {
    if let Some(gate) = gate.take() {
        gate.rollback().await?;
    }
    Ok(())
}

/// Hold approval at a known query, then see whether the second decision can commit first.
async fn staged_approval_race(
    a: &App,
    proposal: uuid::Uuid,
    gate: sqlx::Transaction<'_, sqlx::Postgres>,
    approval_query: &str,
    decision: &str,
    expected_approval: StatusCode,
) -> R {
    let mut gate = gate;
    let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    let accept = format!("/review/{proposal}/accept");
    let approving = a.post("alex", &accept, Some(json!({})));
    let competing = async {
        let mut gate = Some(gate);
        let raced = async {
            let (approval_pid, query) = transfer_lock_waiter(&a.rt.pool, gate_pid).await?;
            anyhow::ensure!(query.starts_with(approval_query), "approval waited at {query}");
            let deciding = a.post("alex", decision, Some(json!({"reason": "Duplicate upload"})));
            tokio::pin!(deciding);
            let (reply, blocked_at) = tokio::select! {
                reply = &mut deciding => (Some(reply), None),
                blocked = transfer_lock_waiter(&a.rt.pool, approval_pid) => (None, Some(blocked?.1)),
            };
            open_gate(&mut gate).await?;
            let reply = match reply {
                Some(reply) => reply,
                None => deciding.await,
            }?;
            Ok::<_, anyhow::Error>((reply, blocked_at))
        }
        .await;
        open_gate(&mut gate).await?;
        raced
    };
    let (approved, competing) = tokio::join!(approving, competing);
    let ((status, decision), blocked_at) = competing?;
    let (approval_status, approval) = approved?;
    assert!(
        blocked_at.is_none(),
        "review waited for approval at {blocked_at:?}. Review: {status} {decision}. Approval: {approval_status} {approval}"
    );
    assert_eq!(status, StatusCode::OK, "{decision}");
    assert_eq!(approval_status, expected_approval, "{approval}");
    Ok(())
}

#[tokio::test]
async fn staged_approval_allows_another_review_decision_during_verification() -> R {
    use ownhealth_core::review::{ReviewItemIn, create_item};

    let a = app().await?;
    let pdf = glucose_pdf("LN-VERIFY-RACE");
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &pdf).await?;
    let mut setup = a.rt.pool.begin().await?;
    let other = create_item(
        &mut setup,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(a.family.profile("alex")),
            kind: "job_failed".into(),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    setup.commit().await?;

    // Pause the real streaming query after approval has done its initial permission checks.
    let mut gate = a.rt.pool.begin().await?;
    sqlx::query("lock table import_transfer_chunk in access exclusive mode")
        .execute(&mut *gate)
        .await?;
    staged_approval_race(
        &a,
        queued.proposal_id,
        gate,
        "select byte_offset, ciphertext",
        &format!("/review/{other}/dismiss"),
        StatusCode::OK,
    )
    .await
}

async fn while_staged_approval_verifies<T>(
    a: &App,
    proposal: uuid::Uuid,
    compete: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<((StatusCode, serde_json::Value), T)> {
    let mut gate = a.rt.pool.begin().await?;
    // Pause verification at its first chunk query, after the visibility checks.
    sqlx::query("lock table import_transfer_chunk in access exclusive mode")
        .execute(&mut *gate)
        .await?;
    let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    let accept = format!("/review/{proposal}/accept");
    let competing = async {
        let mut gate = Some(gate);
        let raced = async {
            let (_, query) = transfer_lock_waiter(&a.rt.pool, gate_pid).await?;
            anyhow::ensure!(
                query.starts_with("select byte_offset, ciphertext"),
                "approval waited at {query}"
            );
            compete.await
        }
        .await;
        open_gate(&mut gate).await?;
        raced
    };
    let (approval, competing) = tokio::join!(a.post("alex", &accept, Some(json!({}))), competing);
    Ok((approval?, competing?))
}

async fn profile_writer_and_proposer_mcp(a: &App, token: &str, phase: &str) -> R {
    use tower::ServiceExt;

    let request = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/list")
        .body(Body::from(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list",
                "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                                     "io.modelcontextprotocol/clientCapabilities": {}}}})
            .to_string(),
        ))?;
    let writer = sqlx::query_scalar::<_, uuid::Uuid>("select id from profile where id = $1 for no key update nowait")
        .bind(a.family.profile("alex"))
        .fetch_one(&a.rt.pool);
    let mcp = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        ownhealth_mcp::router(a.rt.clone()).oneshot(request),
    );
    let (writer, mcp) = tokio::join!(writer, mcp);
    anyhow::ensure!(
        writer.is_ok() && mcp.is_ok(),
        "profile writer: {writer:?}. MCP request finished during {phase}: {}",
        mcp.is_ok()
    );
    let response = mcp??;
    assert_eq!(response.status(), StatusCode::OK);
    let rpc: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1 << 20).await?)?;
    assert!(rpc["result"]["tools"].is_array(), "{rpc}");
    Ok(())
}

#[tokio::test]
async fn staged_approval_allows_profile_writes_and_proposer_mcp_during_verification() -> R {
    let a = app().await?;
    let token = new_transfer_token(&a).await?;
    let pdf = glucose_pdf("LN-VERIFY-WRITERS");
    let queued = stage_document(&a, token.id, "synthetic.pdf", &pdf).await?;
    let ((status, body), ()) = while_staged_approval_verifies(
        &a,
        queued.proposal_id,
        profile_writer_and_proposer_mcp(&a, &token.plaintext, "verification"),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

#[tokio::test]
async fn staged_approval_allows_profile_writes_and_proposer_mcp_during_file_preparation() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::import_transfer::pause_staged_filing;
    use ownhealth_core::keys::RECORD;

    let a = app().await?;
    let profile = a.family.profile("alex");
    let token = new_transfer_token(&a).await?;
    let mut pdf = glucose_pdf("LN-FILING-WRITERS");
    // A whole record at the end must carry the final flag, just like a short record.
    pdf.resize(2 * RECORD, b' ');
    let queued = stage_document(&a, token.id, "synthetic.pdf", &pdf).await?;
    let (arrival, release) = pause_staged_filing(profile);
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let competing = async {
        tokio::time::timeout(std::time::Duration::from_secs(15), arrival).await??;
        let result = profile_writer_and_proposer_mcp(&a, &token.plaintext, "file preparation").await;
        let _ = release.send(());
        result
    };
    let (approved, competed) = tokio::join!(a.post("alex", &accept, Some(json!({}))), competing);
    competed?;
    let (status, body) = approved?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut reader =
        a.rt.blobs
            .open_seek(BlobOwner::Profile(profile), &transfer_digest(&pdf))?;
    let mut filed = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut filed)?;
    assert_eq!(filed, pdf);
    assert!(
        std::fs::read_dir(a.rt.settings.blobs_path().join("tmp"))?
            .next()
            .is_none()
    );
    Ok(())
}

/// An approval whose file preparation ends while another approval of the same proposal committed
/// replays that approval, whatever stopped its own: the proposer lost access, or the disk failed.
async fn staged_approval_replays_a_committed_approval(revoke: bool) -> R {
    use ownhealth_core::documents::import_transfer::{fail_staged_filing, pause_staged_filing};

    let a = app().await?;
    let profile = a.family.profile("alex");
    let token = new_transfer_token(&a).await?;
    let queued = stage_document(&a, token.id, "synthetic.pdf", &glucose_pdf("LN-FILING-REPLAY")).await?;
    let (arrival, release) = pause_staged_filing(profile);
    if !revoke {
        fail_staged_filing(profile);
    }
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let decided = async {
        tokio::time::timeout(std::time::Duration::from_secs(15), arrival).await??;
        // What a committed approval from another request leaves behind.
        sqlx::query("update review_item set status = 'accepted', decided_by = $2, decided_at = now() where id = $1")
            .bind(queued.proposal_id)
            .bind(a.family.user("alex"))
            .execute(&a.rt.pool)
            .await?;
        if revoke {
            sqlx::query("update api_token set revoked_at = now() where id = $1")
                .bind(token.id)
                .execute(&a.rt.pool)
                .await?;
        }
        let _ = release.send(());
        Ok::<_, anyhow::Error>(())
    };
    let (approved, decided) = tokio::join!(a.post("alex", &accept, Some(json!({}))), decided);
    decided?;
    let (status, body) = approved?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        a.count("select count(*) from audit_event where action = 'mcp_change_accept_replay'")
            .await?,
        1
    );
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert!(
        std::fs::read_dir(a.rt.settings.blobs_path().join("tmp"))?
            .next()
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn staged_approval_replays_a_committed_approval_after_the_proposer_lost_access() -> R {
    staged_approval_replays_a_committed_approval(true).await
}

#[tokio::test]
async fn staged_approval_replays_a_committed_approval_after_a_disk_error() -> R {
    staged_approval_replays_a_committed_approval(false).await
}

/// A preparation that finds the proposer's access already gone leaves the refusal to the locked
/// proposal. An approval that committed meanwhile makes this request its replay. Without one, the
/// refusal still stands.
#[tokio::test]
async fn staged_approval_prepared_after_the_proposer_lost_access_replays_a_committed_approval() -> R {
    use ownhealth_core::documents::import_transfer::{approve, prepare_approval};

    let a = app().await?;
    let token = new_transfer_token(&a).await?;
    let accepted = stage_document(&a, token.id, "synthetic-a.pdf", &glucose_pdf("LN-PREPARE-REPLAY")).await?;
    let refused = stage_document(&a, token.id, "synthetic-b.pdf", &glucose_pdf("LN-PREPARE-REFUSED")).await?;
    sqlx::query("update api_token set revoked_at = now() where id = $1")
        .bind(token.id)
        .execute(&a.rt.pool)
        .await?;
    let reviewer = ownhealth_core::access::Principal::session(a.family.user("alex"), a.family.household_id);
    let mut conn = a.rt.pool.acquire().await?;
    let mut prepared = Vec::new();
    for proposal in [accepted.proposal_id, refused.proposal_id] {
        let item = ownhealth_core::review::get_item(&mut conn, proposal)
            .await?
            .ok_or_else(|| anyhow::anyhow!("the proposal is gone"))?;
        prepared.push(
            prepare_approval(&a.rt.pool, &a.rt.blobs, &reviewer, &item, None)
                .await
                .map_err(|error| anyhow::anyhow!("refused before the proposal was locked: {error:?}"))?,
        );
    }
    // What a committed approval from another request leaves behind.
    sqlx::query("update review_item set status = 'accepted', decided_by = $2, decided_at = now() where id = $1")
        .bind(accepted.proposal_id)
        .bind(a.family.user("alex"))
        .execute(&a.rt.pool)
        .await?;
    let mut prepared = prepared.into_iter();
    let replayed = approve(
        &mut conn,
        &a.rt.blobs,
        &reviewer,
        prepared.next().expect("two preparations"),
    )
    .await?;
    assert!(replayed.is_empty(), "{replayed:?}");
    let error = approve(
        &mut conn,
        &a.rt.blobs,
        &reviewer,
        prepared.next().expect("two preparations"),
    )
    .await
    .expect_err("the proposer lost access and nothing was approved");
    assert!(
        matches!(&error, ownhealth_core::Error::Review(message) if message.contains("can no longer be approved")),
        "{error:?}"
    );
    assert_eq!(
        a.count("select count(*) from audit_event where action = 'mcp_change_accept_replay'")
            .await?,
        1
    );
    assert_eq!(a.count("select count(*) from document").await?, 0);
    Ok(())
}

async fn fail_staged_approval_commit(a: &App) -> anyhow::Result<(sqlx::Transaction<'_, sqlx::Postgres>, i32)> {
    sqlx::raw_sql(
        "create function fail_approval_commit() returns trigger language plpgsql as $$
         begin
             perform pg_advisory_xact_lock(121217);
             raise exception 'forced approval rollback' using errcode = 'check_violation';
         end;
         $$;
         create constraint trigger fail_approval_commit after update on import_transfer
         deferrable initially deferred for each row execute function fail_approval_commit()",
    )
    .execute(&a.rt.pool)
    .await?;
    let mut gate = a.rt.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from pg_advisory_xact_lock(121217)")
        .fetch_one(&mut *gate)
        .await?;
    Ok((gate, blocker))
}

#[tokio::test]
async fn staged_approval_commit_failure_removes_the_published_blob() -> R {
    use ownhealth_core::blobs::BlobOwner;

    let a = app().await?;
    let owner = BlobOwner::Profile(a.family.profile("alex"));
    let pdf = glucose_pdf("LN-FILING-ROLLBACK");
    let sha = transfer_digest(&pdf);
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &pdf).await?;
    let (gate, blocker) = fail_staged_approval_commit(&a).await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let observe = async {
        let mut gate = Some(gate);
        let seen = async {
            let (_, query) = transfer_lock_waiter(&a.rt.pool, blocker).await?;
            Ok::<_, anyhow::Error>((query, a.rt.blobs.is_sealed(owner, &sha)?))
        }
        .await;
        open_gate(&mut gate).await?;
        let (query, published) = seen?;
        anyhow::ensure!(query.eq_ignore_ascii_case("commit"), "approval waited at {query}");
        anyhow::ensure!(published, "approval reached COMMIT before publishing the blob");
        Ok::<_, anyhow::Error>(())
    };
    let (approved, observed) = tokio::join!(a.post("alex", &accept, Some(json!({}))), observe);
    observed?;
    let (status, body) = approved?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert_eq!(a.count("select count(*) from job where kind = 'import.pdf'").await?, 0);
    assert_eq!(
        a.count("select count(*) from review_item where status = 'open'")
            .await?,
        1
    );
    assert!(!a.rt.blobs.exists(owner, &sha), "the rolled-back import left a blob");
    assert!(
        std::fs::read_dir(a.rt.settings.blobs_path().join("tmp"))?
            .next()
            .is_none()
    );
    Ok(())
}

async fn interrupt_staged_approval(a: &App) -> anyhow::Result<String> {
    use ownhealth_core::blobs::BlobOwner;

    let owner = BlobOwner::Profile(a.family.profile("alex"));
    let pdf = glucose_pdf("LN-FILING-RECOVERY");
    let sha = transfer_digest(&pdf);
    let queued = stage_document(a, transfer_token(a).await?, "synthetic.pdf", &pdf).await?;
    let (gate, blocker) = fail_staged_approval_commit(a).await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let (_, query) = tokio::select! {
        reply = a.post("alex", &accept, Some(json!({}))) => anyhow::bail!("approval finished early: {reply:?}"),
        waiting = transfer_lock_waiter(&a.rt.pool, blocker) => waiting?,
    };
    assert!(query.eq_ignore_ascii_case("commit"), "approval waited at {query}");
    assert!(a.rt.blobs.is_sealed(owner, &sha)?);
    // The request was dropped at COMMIT. The independent job is all that can clean up now.
    gate.rollback().await?;
    Ok(sha)
}

#[tokio::test]
async fn staged_approval_recovery_removes_the_blob_after_the_request_is_lost() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::jobs::{JobContext, run_one};

    ownhealth_core::documents::import_transfer::register_cleanup();
    let a = app().await?;
    let sha = interrupt_staged_approval(&a).await?;
    let owner = BlobOwner::Profile(a.family.profile("alex"));
    let kind = "blobs.settle_reviewed";
    let job: i64 = sqlx::query_scalar("update job set run_after = now() where kind = $1 returning id")
        .bind(kind)
        .fetch_one(&a.rt.pool)
        .await?;
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let kinds = [kind.to_owned()];
    assert_eq!(run_one(&ctx, "core", Some(&kinds)).await?.map(|ran| ran.id), Some(job));
    let state: String = sqlx::query_scalar("select state from job where id = $1")
        .bind(job)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done");
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert!(!a.rt.blobs.exists(owner, &sha), "recovery left the rolled-back blob");
    Ok(())
}

#[tokio::test]
async fn staged_approval_recovery_files_a_review_item_after_its_final_attempt() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};

    ownhealth_core::documents::import_transfer::register_cleanup();
    let a = app().await?;
    interrupt_staged_approval(&a).await?;
    let kind = "blobs.settle_reviewed";
    // Valid hex with an invalid seal makes recovery fail with a retryable decryption error.
    let job: i64 = sqlx::query_scalar(
        "update job
         set run_after = now(), attempts = max_attempts - 1,
             payload = jsonb_set(payload, '{sealed}', to_jsonb('00'::text))
         where kind = $1 returning id",
    )
    .bind(kind)
    .fetch_one(&a.rt.pool)
    .await?;
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let kinds = [kind.to_owned()];
    assert_eq!(run_one(&ctx, "core", Some(&kinds)).await?.map(|ran| ran.id), Some(job));

    let (state, attempts, max_attempts): (String, i32, i32) =
        sqlx::query_as("select state, attempts, max_attempts from job where id = $1")
            .bind(job)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(state, "dead");
    assert_eq!(attempts, max_attempts);
    let item: Option<(Option<uuid::Uuid>, Option<uuid::Uuid>)> = sqlx::query_as(
        "select household_id, profile_id from review_item
         where kind = 'job_failed' and status = 'open' and payload->>'job_id' = $1",
    )
    .bind(job.to_string())
    .fetch_optional(&a.rt.pool)
    .await?;
    assert_eq!(
        item,
        Some((Some(a.family.household_id), Some(a.family.profile("alex")))),
        "the household did not get a failed-job review item"
    );
    Ok(())
}

#[tokio::test]
async fn staged_approval_rollback_keeps_a_blob_adopted_by_another_upload() -> R {
    use ownhealth_core::blobs::BlobOwner;

    let a = app().await?;
    let owner = BlobOwner::Profile(a.family.profile("alex"));
    let pdf = glucose_pdf("LN-FILING-ADOPTED");
    let sha = transfer_digest(&pdf);
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &pdf).await?;
    let (gate, blocker) = fail_staged_approval_commit(&a).await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let adopt = async {
        let mut gate = Some(gate);
        let adopted = async {
            let (_, query) = transfer_lock_waiter(&a.rt.pool, blocker).await?;
            anyhow::ensure!(query.eq_ignore_ascii_case("commit"), "approval waited at {query}");
            anyhow::ensure!(a.rt.blobs.is_sealed(owner, &sha)?, "the provisional blob did not land");
            // Ordinary upload producers may store before they obtain the database blob lock.
            Ok::<_, anyhow::Error>(a.rt.blobs.put_bytes(owner, &pdf)?)
        }
        .await;
        open_gate(&mut gate).await?;
        adopted
    };
    let (approved, adopted) = tokio::join!(a.post("alex", &accept, Some(json!({}))), adopt);
    assert_eq!(adopted?, sha);
    let (status, body) = approved?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert!(a.rt.blobs.is_sealed(owner, &sha)?);
    let (status, body) = a
        .upload("alex", &[("profile", "alex")], &[("synthetic.pdf", &pdf)])
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(a.count("select count(*) from document").await?, 1);
    Ok(())
}

#[tokio::test]
async fn staged_approval_rechecks_proposer_permission_revoked_during_verification() -> R {
    let a = app().await?;
    let token = transfer_token(&a).await?;
    let pdf = glucose_pdf("LN-VERIFY-REVOKED");
    let queued = stage_document(&a, token, "synthetic.pdf", &pdf).await?;
    let ((status, body), revoked) = while_staged_approval_verifies(&a, queued.proposal_id, async {
        let mut tx = a.rt.pool.begin().await?;
        sqlx::query("set local lock_timeout = '2s'").execute(&mut *tx).await?;
        let rows = sqlx::query("update api_token set scopes = array_remove(scopes, 'read:labs') where id = $1")
            .bind(token)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(rows)
    })
    .await?;
    assert_eq!(revoked, 1);
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("current permissions"), "{body}");
    assert_eq!(
        a.count("select count(*) from review_item where status = 'open'")
            .await?,
        1
    );
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert_eq!(a.count("select count(*) from job where kind = 'import.pdf'").await?, 0);
    Ok(())
}

#[tokio::test]
async fn staged_approval_replays_when_two_verified_requests_queue_for_the_blob() -> R {
    use ownhealth_core::documents::import_transfer::approvals_waiting_to_verify;
    use ownhealth_core::lock_set::{BlobMode, lock_blob};

    let a = app().await?;
    sqlx::query(
        "update profile_grant set role = 'caregiver', categories = array['read:labs']
         where profile_id = $1 and user_id = $2",
    )
    .bind(a.family.profile("alex"))
    .bind(a.family.user("sam"))
    .execute(&a.rt.pool)
    .await?;
    let pdf = glucose_pdf("LN-VERIFY-REPLAY");
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &pdf).await?;
    let mut gate = a.rt.pool.begin().await?;
    lock_blob(
        &mut gate,
        a.family.profile("alex"),
        &transfer_digest(&pdf),
        BlobMode::Exclusive,
    )
    .await?;
    let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let approve = |who| a.post(who, &accept, Some(json!({})));
    let second = async {
        let mut gate = Some(gate);
        let raced = async {
            let (_, query) = transfer_lock_waiter(&a.rt.pool, gate_pid).await?;
            anyhow::ensure!(
                query.starts_with("select pg_advisory_xact_lock"),
                "first approval waited at {query}"
            );
            let release = async {
                // The second request waits for the first one's verification, before it spools a copy.
                tokio::time::timeout(std::time::Duration::from_secs(15), async {
                    while approvals_waiting_to_verify(queued.proposal_id) != 1 {
                        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                    }
                })
                .await
                .map_err(|_| anyhow::anyhow!("the second approval did not wait for the first"))?;
                let spools = std::fs::read_dir(a.rt.settings.blobs_path().join("tmp"))?
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with("copy-import-transfer-"))
                    .count();
                anyhow::ensure!(spools == 1, "{spools} verification copies while one approval verified");
                open_gate(&mut gate).await?;
                Ok::<_, anyhow::Error>(())
            };
            let (second, released) = tokio::join!(approve("sam"), release);
            released?;
            second
        }
        .await;
        open_gate(&mut gate).await?;
        raced
    };
    let (first, second) = tokio::join!(approve("alex"), second);
    let (status, body) = first?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "accepted");
    assert_eq!(second?, (status, body));
    for (action, who) in [("mcp_change_accept", "alex"), ("mcp_change_accept_replay", "sam")] {
        let actors: Vec<uuid::Uuid> = sqlx::query_scalar("select actor_id from audit_event where action = $1")
            .bind(action)
            .fetch_all(&a.rt.pool)
            .await?;
        assert_eq!(actors, [a.family.user(who)], "{action}");
    }
    assert_eq!(a.count("select count(*) from document").await?, 1);
    assert_eq!(a.count("select count(*) from job where kind = 'import.pdf'").await?, 1);
    Ok(())
}

/// A manual upload lands its files under its claims, after it waits for the profile: a removal of the
/// same bytes queued before (a duplicate arrival's) that runs while the upload waits finds no file of
/// the upload to delete, and the upload's importer opens the file it filed.
#[tokio::test]
async fn a_manual_upload_keeps_its_file_from_a_removal_that_runs_while_it_waits() -> R {
    use ownhealth_core::blobs::BlobOwner;
    let a = app().await?;
    let alex = a.family.profile("alex");
    let pdf = glucose_pdf("LN-UPLOAD-REMOVAL");
    let sha = transfer_digest(&pdf);
    // a write of Alex's profile holds the upload at its profile lock, after the perms check
    let mut gate = a.rt.pool.begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for no key update")
        .bind(alex)
        .fetch_one(&mut *gate)
        .await?;
    let remove = async {
        transfer_lock_waiter(&a.rt.pool, gate_pid).await?;
        let mut tx = a.rt.pool.begin().await?;
        let _ = ownhealth_core::blobs::remove_unheld_upload(&mut tx, &a.rt.blobs, alex, &sha).await?;
        tx.commit().await?;
        gate.rollback().await?;
        Ok::<_, anyhow::Error>(())
    };
    let files = [("x.pdf", pdf.as_slice())];
    let (uploaded, removed) = tokio::join!(a.upload("alex", &[("profile", "alex")], &files), remove);
    removed?;
    let (status, body) = uploaded?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        a.rt.blobs.exists(BlobOwner::Profile(alex), &sha),
        "the upload filed a document and queued its importer for a file a removal had deleted"
    );
    Ok(())
}

#[tokio::test]
async fn staged_approval_waits_for_profile_deletion_before_locking_the_item() -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    let pdf = glucose_pdf("LN-VERIFY-DELETING");
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &pdf).await?;

    let mut deleting = a.rt.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(profile)
        .fetch_one(&mut *deleting)
        .await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let delete = async {
        let (_, query) = transfer_lock_waiter(&a.rt.pool, blocker).await?;
        anyhow::ensure!(
            query.starts_with("select id from profile"),
            "approval waited at {query}"
        );
        // The approval is ready to commit. It must wait on the profile while the item stays free.
        sqlx::query("select id from review_item where id = $1 for update nowait")
            .bind(queued.proposal_id)
            .execute(&mut *deleting)
            .await?;
        ownhealth_auth::household::delete_profile(&mut deleting, profile).await?;
        deleting.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (approved, deleted) = tokio::join!(a.post("alex", &accept, Some(json!({}))), delete);
    deleted?;
    let (status, body) = approved?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert_eq!(a.count("select count(*) from job where kind = 'import.pdf'").await?, 0);
    Ok(())
}

#[tokio::test]
async fn staged_approval_loses_cleanly_to_a_concurrent_rejection() -> R {
    use ownhealth_core::lock_set::{BlobMode, lock_blob};

    let a = app().await?;
    let pdf = glucose_pdf("LN-REJECT-RACE");
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &pdf).await?;
    let mut gate = a.rt.pool.begin().await?;
    let sha = transfer_digest(&pdf);
    lock_blob(&mut gate, a.family.profile("alex"), &sha, BlobMode::Exclusive).await?;
    // Hold approval after verification but before it can lock the proposal.
    staged_approval_race(
        &a,
        queued.proposal_id,
        gate,
        "select pg_advisory_xact_lock",
        &format!("/review/{}/reject", queued.proposal_id),
        StatusCode::CONFLICT,
    )
    .await?;
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 0);
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert_eq!(a.count("select count(*) from job where kind = 'import.pdf'").await?, 0);
    Ok(())
}

#[tokio::test]
async fn reviewed_approval_dispatches_once_and_keeps_pdf_candidates_in_review() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};

    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let pdf = glucose_pdf("LN-APPROVED");
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &pdf).await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let (first, second) = tokio::join!(
        a.post("alex", &accept, Some(json!({}))),
        a.post("alex", &accept, Some(json!({})))
    );
    let (code, response) = first?;
    assert_eq!(code, StatusCode::OK, "{response}");
    assert_eq!(second?, (code, response.clone()));
    assert_eq!(response["result_ids"], json!([]));
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 0);
    assert_eq!(a.count("select count(*) from job where kind = 'import.pdf'").await?, 1);
    let (doc_id, job_id, metadata): (uuid::Uuid, i64, Vec<u8>) =
        sqlx::query_as("select document_id, job_id, metadata from import_transfer where id = $1")
            .bind(queued.upload_id)
            .fetch_one(&a.rt.pool)
            .await?;
    assert!(metadata.is_empty());
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    assert_eq!(
        run_one(&ctx, "core", Some(&["import.pdf".into()]))
            .await?
            .expect("approval queued the import job")
            .id,
        job_id
    );
    let (state, result): (String, serde_json::Value) = sqlx::query_as("select state, result from job where id = $1")
        .bind(job_id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done");
    assert_eq!(result["accepted"], 0, "{result}");
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from review_item where document_id = $1 and status = 'open' and kind = 'candidate_row'",
        )
        .bind(doc_id)
        .fetch_one(&a.rt.pool)
        .await?,
        1
    );
    assert_eq!(a.count("select count(*) from observation").await?, 0);
    Ok(())
}

#[tokio::test]
async fn reviewed_approval_rechecks_the_proposer_before_consuming_staging() -> R {
    let a = app().await?;
    let token = transfer_token(&a).await?;
    let queued = stage_document(&a, token, "synthetic.pdf", &glucose_pdf("LN-GRANTS")).await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    sqlx::query("update api_token set scopes = array['write:propose'] where id = $1")
        .bind(token)
        .execute(&a.rt.pool)
        .await?;
    let (code, lost_scope) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_eq!(code, StatusCode::CONFLICT, "{lost_scope}");
    sqlx::query("update api_token set scopes = array['write:propose', 'read:labs'], revoked_at = now() where id = $1")
        .bind(token)
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(a.post("alex", &accept, Some(json!({}))).await?, (code, lost_scope));
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 1);
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert_eq!(a.count("select count(*) from job where kind = 'import.pdf'").await?, 0);
    assert_eq!(
        a.count("select count(*) from review_item where status = 'open'")
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn reviewed_approval_hides_the_proposal_from_reviewers_without_its_category() -> R {
    let a = app().await?;
    let queued = stage_document(
        &a,
        transfer_token(&a).await?,
        "synthetic.pdf",
        &glucose_pdf("LN-HIDDEN"),
    )
    .await?;
    sqlx::query(
        "update profile_grant set role = 'caregiver', categories = array['read:records']
         where profile_id = $1 and user_id = $2",
    )
    .bind(a.family.profile("alex"))
    .bind(a.family.user("sam"))
    .execute(&a.rt.pool)
    .await?;
    let missing = a
        .post("sam", &format!("/review/{}/accept", uuid::Uuid::nil()), Some(json!({})))
        .await?;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    let hidden = a
        .post(
            "sam",
            &format!("/review/{}/accept", queued.proposal_id),
            Some(json!({})),
        )
        .await?;
    assert_eq!(hidden, missing);
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 1);
    assert_eq!(a.count("select count(*) from job where kind = 'import.pdf'").await?, 0);
    Ok(())
}

#[tokio::test]
async fn reviewed_approval_does_not_reactivate_a_duplicate_hidden_from_the_proposer() -> R {
    let a = app().await?;
    let pdf = glucose_pdf("LN-HIDDEN-DUPLICATE");
    let (code, upload) = a
        .upload("alex", &[("profile", "alex")], &[("synthetic.pdf", &pdf)])
        .await?;
    assert_eq!(code, StatusCode::OK, "{upload}");
    sqlx::query("update document set doc_type = 'lab_report', status = 'retracted', flags = '{\"sensitive\": 1}'")
        .execute(&a.rt.pool)
        .await?;
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &pdf).await?;
    let (code, result) = a
        .post(
            "alex",
            &format!("/review/{}/accept", queued.proposal_id),
            Some(json!({})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{result}");
    assert_eq!(result["result_ids"], json!([]));
    assert_eq!(
        a.count("select count(*) from document where status = 'active'").await?,
        0
    );
    assert_eq!(a.count("select count(*) from job where kind = 'import.pdf'").await?, 1);
    assert_eq!(
        a.count("select count(*) from import_transfer where document_id is not null")
            .await?,
        0
    );
    Ok(())
}

/// An upload in parts is logged with the size of each part. They add up to the size of the file, so neither the log
/// page nor the archive shows them, and the other entries of the upload keep what they say (#599).
#[tokio::test]
async fn the_log_tells_no_size_of_an_upload_sent_by_an_assistant() -> R {
    let a = app().await?;
    let pdf = glucose_pdf("LN-LOGGED-SIZE");
    let token = transfer_token(&a).await?;
    stage_document(&a, token, "synthetic.pdf", &pdf).await?;
    let stored: Vec<Option<String>> =
        sqlx::query_scalar("select args_summary from audit_event where action = 'import_append'")
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(stored, [Some(format!("bytes={}", pdf.len()))]);

    let (code, log) = a.get("alex", "/audit?profile=alex&limit=500").await?;
    assert_eq!(code, StatusCode::OK, "{log}");
    let request = Request::post("/profiles/alex/export")
        .header(header::COOKIE, a.cookie("alex").await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"fmt": "zip"}).to_string()))?;
    let (code, _, zip) = a.send_raw(request).await?;
    assert_eq!(code, StatusCode::OK);
    let files = ownhealth_auth::testing::unzip(&zip)?;
    let raw = files.get("ownhealth/audit_event.ndjson").cloned().unwrap_or_default();
    let mut in_zip = Vec::new();
    for line in String::from_utf8(raw)?.lines() {
        in_zip.push(serde_json::from_str::<serde_json::Value>(line)?);
    }
    let on_page = log["items"].as_array().cloned().unwrap_or_default();
    for (view, entries) in [("page", on_page), ("archive", in_zip)] {
        let args = |action: &str| {
            let of_action = entries.iter().filter(|e| e["action"] == action);
            of_action.map(|e| e["args_summary"].clone()).collect::<Vec<_>>()
        };
        assert_eq!(args("import_append"), [json!(null)], "{view} tells the size");
        assert_eq!(args("import_begin"), [json!("document")], "{view}");
        assert_eq!(args("import_submit"), [json!("document")], "{view}");
    }
    Ok(())
}

/// Issue 599: the card of an accepted upload does not tell whether it repeated a file that the proposer may not see.
/// Its twin, an upload of an ordinary new file, reads the same, for the person who accepted both and for a reader
/// who did not.
#[tokio::test]
async fn an_accepted_hidden_duplicate_reads_as_an_accepted_new_file() -> R {
    let a = app().await?;
    let hidden = glucose_pdf("LN-HIDDEN-DUPLICATE");
    let new = glucose_pdf("LN-VISIBLE-ORDINARY-WITH-A-LONGER-NUMBER");
    // a card that told the size would differ from its twin
    assert_ne!(hidden.len(), new.len());
    let (code, upload) = a
        .upload("alex", &[("profile", "alex")], &[("synthetic.pdf", &hidden)])
        .await?;
    assert_eq!(code, StatusCode::OK, "{upload}");
    sqlx::query("update document set doc_type = 'lab_report', flags = '{\"sensitive\": 1}'")
        .execute(&a.rt.pool)
        .await?;
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories) \
         values ($1, $2, 'caregiver', '{read:records,read:labs}') \
         on conflict (user_id, profile_id) do update set role = excluded.role, categories = excluded.categories",
    )
    .bind(a.family.profile("alex"))
    .bind(a.family.user("sam"))
    .execute(&a.rt.pool)
    .await?;
    let token = transfer_token(&a).await?;
    let mut sent = Vec::new();
    for pdf in [&hidden, &new] {
        let item = stage_document(&a, token, "synthetic.pdf", pdf).await?.proposal_id;
        let (code, result) = a
            .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
            .await?;
        assert_eq!(code, StatusCode::OK, "{result}");
        sent.push(item);
    }
    // the first became no document and says so nowhere, the second is a new file
    let landed: Vec<bool> = sqlx::query_scalar(
        "select document_id is not null from import_transfer where proposal_id = any($1) order by 1",
    )
    .bind(&sent)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(landed, [false, true]);

    for who in ["alex", "sam"] {
        let (code, list) = a.get(who, "/review?profile=alex&status=accepted").await?;
        assert_eq!(code, StatusCode::OK, "{list}");
        let listed = list["items"].as_array().cloned().unwrap_or_default();
        let mut cards = Vec::new();
        for id in &sent {
            let (code, one) = a.get(who, &format!("/review/{id}")).await?;
            assert_eq!(code, StatusCode::OK, "{who}: {one}");
            let in_list = listed.iter().find(|item| item["id"] == json!(id)).cloned();
            let mut pair = [in_list.unwrap_or_default(), one];
            for item in &mut pair {
                assert_eq!(item["id"], json!(id), "{who}: {item}");
                let fields = item.as_object_mut().map(std::mem::take).unwrap_or_default();
                let own = ["id", "created_at", "decided_at"];
                *item = fields
                    .into_iter()
                    .filter(|(key, _)| !own.contains(&key.as_str()))
                    .collect();
            }
            cards.push(pair);
        }
        assert_eq!(
            cards[0], cards[1],
            "{who} can tell the hidden duplicate from the new file"
        );
    }
    Ok(())
}

/// An approval that lands no file of its own, here because the duplicate is hidden from the proposer,
/// settles its upload under the blob locks, as a rollback does: it never clears a marker that another
/// approval of the same name has just made. While a backup copies the files, it leaves the settle to
/// its job.
#[tokio::test]
async fn reviewed_approval_that_lands_no_file_settles_under_the_blob_locks() -> R {
    use ownhealth_core::blobs::{end_copy, hold_for_copy};

    let a = app().await?;
    let pdf = glucose_pdf("LN-HIDDEN-SETTLE");
    let (code, upload) = a
        .upload("alex", &[("profile", "alex")], &[("synthetic.pdf", &pdf)])
        .await?;
    assert_eq!(code, StatusCode::OK, "{upload}");
    sqlx::query("update document set doc_type = 'lab_report', status = 'retracted', flags = '{\"sensitive\": 1}'")
        .execute(&a.rt.pool)
        .await?;
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &pdf).await?;
    let mut backup = a.rt.pool.acquire().await?;
    hold_for_copy(&mut backup).await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let accepted = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        a.post("alex", &accept, Some(json!({}))),
    )
    .await;
    let settles = a
        .count("select count(*) from job where kind = 'blobs.settle_reviewed' and state = 'queued'")
        .await;
    end_copy(&mut backup).await?;
    let (code, result) = accepted.map_err(|_| anyhow::anyhow!("the approval waited for the backup"))??;
    assert_eq!(code, StatusCode::OK, "{result}");
    assert_eq!(result["result_ids"], json!([]));
    assert_eq!(
        settles?, 1,
        "the approval settled its upload without the blob locks while a backup copied"
    );
    Ok(())
}

/// An approval that lands its own file settles it under the blob locks too: by then the file may be
/// gone (a FIT worker stores another digest) and another approval may be publishing the same name.
/// While a backup copies the files, it leaves the settle to its job, which then keeps the file the new
/// document names.
#[tokio::test]
async fn reviewed_approval_that_lands_its_file_settles_under_the_blob_locks() -> R {
    use ownhealth_core::blobs::{BlobOwner, end_copy, hold_for_copy};
    use ownhealth_core::jobs::{JobContext, run_one};

    ownhealth_core::documents::import_transfer::register_cleanup();
    let a = app().await?;
    let queued = stage_document(
        &a,
        transfer_token(&a).await?,
        "synthetic.pdf",
        &glucose_pdf("LN-LANDED-SETTLE"),
    )
    .await?;
    let mut backup = a.rt.pool.acquire().await?;
    hold_for_copy(&mut backup).await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let accepted = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        a.post("alex", &accept, Some(json!({}))),
    )
    .await;
    let settles = a
        .count("select count(*) from job where kind = 'blobs.settle_reviewed' and state = 'queued'")
        .await;
    end_copy(&mut backup).await?;
    let (code, result) = accepted.map_err(|_| anyhow::anyhow!("the approval waited for the backup"))??;
    assert_eq!(code, StatusCode::OK, "{result}");
    assert_eq!(
        settles?, 1,
        "the approval settled its landed upload without the blob locks while a backup copied"
    );
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document")
        .fetch_one(&a.rt.pool)
        .await?;
    let kind = "blobs.settle_reviewed";
    let job: i64 = sqlx::query_scalar("update job set run_after = now() where kind = $1 returning id")
        .bind(kind)
        .fetch_one(&a.rt.pool)
        .await?;
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let kinds = [kind.to_owned()];
    assert_eq!(run_one(&ctx, "core", Some(&kinds)).await?.map(|ran| ran.id), Some(job));
    let state: String = sqlx::query_scalar("select state from job where id = $1")
        .bind(job)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done");
    assert!(
        a.rt.blobs.exists(BlobOwner::Profile(a.family.profile("alex")), &sha),
        "the settle removed the file the approved document names"
    );
    Ok(())
}

#[tokio::test]
async fn reviewed_periodic_staging_cleanup_keeps_open_proposals() -> R {
    use ownhealth_core::documents::import_transfer::clear_expired;

    let a = app().await?;
    let queued = stage_document(
        &a,
        transfer_token(&a).await?,
        "synthetic.pdf",
        &glucose_pdf("LN-EXPIRY"),
    )
    .await?;
    // One submitted transfer and one abandoned transfer, both past their original expiry.
    let abandoned: uuid::Uuid = sqlx::query_scalar(
        "insert into import_transfer (id, profile_id, household_id, token_id, kind, metadata, expected_bytes, expires_at)
         select gen_random_uuid(), profile_id, household_id, token_id, kind, metadata, expected_bytes, '2000-01-01'
         from import_transfer where id = $1 returning id",
    )
    .bind(queued.upload_id)
    .fetch_one(&a.rt.pool)
    .await?;
    sqlx::query(
        "insert into import_transfer_chunk (transfer_id, byte_offset, ciphertext)
         select $1, byte_offset, ciphertext from import_transfer_chunk where transfer_id = $2",
    )
    .bind(abandoned)
    .bind(queued.upload_id)
    .execute(&a.rt.pool)
    .await?;
    sqlx::query("update import_transfer set expires_at = '2000-01-01'")
        .execute(&a.rt.pool)
        .await?;
    clear_expired(&mut *a.conn().await?, None).await?;
    let remaining: Vec<uuid::Uuid> = sqlx::query_scalar("select transfer_id from import_transfer_chunk")
        .fetch_all(&a.rt.pool)
        .await?;
    assert_eq!(remaining, [queued.upload_id]);
    assert_eq!(
        a.count("select count(*) from import_transfer where octet_length(metadata) > 0")
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn reviewed_approval_rolls_back_the_document_and_claim_when_enqueue_fails() -> R {
    let a = app().await?;
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &glucose_pdf("LN-RETRY")).await?;
    sqlx::raw_sql(
        "create function refuse_test_job() returns trigger language plpgsql as $$
         begin raise exception 'synthetic enqueue failure'; end;
         $$;
         create trigger refuse_test_job before insert on job for each row execute function refuse_test_job();",
    )
    .execute(&a.rt.pool)
    .await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    assert_eq!(
        a.post("alex", &accept, Some(json!({}))).await?.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 1);
    assert_eq!(
        a.count("select count(*) from review_item where status = 'open'")
            .await?,
        1
    );
    sqlx::query("drop trigger refuse_test_job on job")
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(a.post("alex", &accept, Some(json!({}))).await?.0, StatusCode::OK);
    assert_eq!(a.count("select count(*) from job where kind = 'import.pdf'").await?, 1);
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 0);
    Ok(())
}

#[tokio::test]
async fn reviewed_pdf_candidate_does_not_disclose_a_prior_sensitive_value() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::SrcRef;

    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let previous = lane_i::obs(
        a.family.profile("alex"),
        "92",
        json!({
            "printed_name": "Glucosa", "alias_group": "glucose", "loinc": "2345-7",
            "sensitivity": ["mental_health"],
        }),
    );
    let mut tx = a.rt.pool.begin().await?;
    let hidden_id = commit_observation(
        &mut tx,
        &previous,
        &SrcRef::New(lane_i::manual_src()),
        CommitOptions::new("person"),
    )
    .await?
    .id;
    tx.commit().await?;
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let kinds = ["import.pdf".into()];
    let file = glucose_pdf("LN-NEW-SYNTHETIC");
    let queued = stage_document(&a, transfer_token(&a).await?, "later.pdf", &file).await?;
    assert_eq!(
        a.post(
            "alex",
            &format!("/review/{}/accept", queued.proposal_id),
            Some(json!({}))
        )
        .await?
        .0,
        StatusCode::OK
    );
    assert!(run_one(&ctx, "core", Some(&kinds)).await?.is_some());
    let id: uuid::Uuid =
        sqlx::query_scalar("select id from review_item where kind = 'candidate_row' and status = 'open'")
            .fetch_one(&a.rt.pool)
            .await?;
    sqlx::query(
        "update profile_grant set role = 'caregiver', categories = array['read:labs']
         where profile_id = $1 and user_id = $2",
    )
    .bind(a.family.profile("alex"))
    .bind(a.family.user("sam"))
    .execute(&a.rt.pool)
    .await?;
    let (code, item) = a.get("sam", &format!("/review/{id}")).await?;
    assert_eq!(code, StatusCode::OK, "{item}");
    assert!(!item.to_string().contains(&hidden_id.to_string()), "{item}");
    assert_eq!(
        a.count("select count(*) from document where supersedes_document is not null or near_duplicate_of is not null")
            .await?,
        0
    );
    assert_eq!(
        a.count("select count(*) from observation where status = 'current'")
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn reviewed_approval_carries_intake_policy_into_the_fhir_job() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};

    ownhealth_ingest_structured::register();
    let a = app().await?;
    let token = fhir_transfer_token(&a).await?;
    let fixture = include_bytes!("../../../../fixtures/fhir/ips-alex.json");
    let queued = stage_document(&a, token, "synthetic-fhir.json", fixture).await?;
    let (code, response) = a
        .post(
            "alex",
            &format!("/review/{}/accept", queued.proposal_id),
            Some(json!({})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{response}");
    assert_eq!(
        a.count("select count(*) from document").await?,
        0,
        "the worker must scan newly approved FHIR before publishing its document"
    );
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let job = run_one(&ctx, "core", Some(&["import.fhir_bundle".into()]))
        .await?
        .expect("approval queued the import job");
    let (state, result): (String, serde_json::Value) = sqlx::query_as("select state, result from job where id = $1")
        .bind(job.id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done");
    assert_eq!(result["accepted"], 0, "{result}");
    assert_eq!(result["queued"], 11, "{result}");
    assert_eq!(a.count("select count(*) from condition").await?, 0);
    assert_eq!(a.count("select count(*) from observation").await?, 0);
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_approval_rejects_an_ordinary_queued_job() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};

    ownhealth_ingest_structured::register();
    let a = app().await?;
    let token = fhir_transfer_token(&a).await?;
    let fixture = include_bytes!("../../../../fixtures/fhir/ips-alex.json");
    let (code, upload) = a
        .upload("alex", &[("profile", "alex")], &[("ordinary.json", fixture)])
        .await?;
    assert_eq!(code, StatusCode::OK, "{upload}");
    let job_id = upload["items"][0]["job_id"].as_i64().expect("ordinary import job");
    let queued = stage_document(&a, token, "reviewed.json", fixture).await?;
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let (code, response) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_eq!(code, StatusCode::CONFLICT, "{response}");
    let (status, staged, linked): (String, bool, Option<i64>) = sqlx::query_as(
        "select r.status, octet_length(t.metadata) > 0, t.job_id
         from import_transfer t join review_item r on r.id = t.proposal_id where t.id = $1",
    )
    .bind(queued.upload_id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!((status.as_str(), staged, linked), ("open", true, None));
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 1);

    // A queued approval from the old dispatcher lacks the new document binding.
    sqlx::query("update job set payload = payload || '{\"reviewed_ingest\":true}' where id = $1")
        .bind(job_id)
        .execute(&a.rt.pool)
        .await?;
    let (code, response) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_eq!(code, StatusCode::CONFLICT, "{response}");
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 1);
    sqlx::query("update job set payload = payload - 'reviewed_ingest' where id = $1")
        .bind(job_id)
        .execute(&a.rt.pool)
        .await?;

    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let kinds = ["import.fhir_bundle".into()];
    let job = run_one(&ctx, "core", Some(&kinds)).await?.expect("ordinary import job");
    assert_eq!(job.id, job_id);
    assert!(job.payload["reviewed_ingest"].is_null());
    let (code, response) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_eq!(code, StatusCode::OK, "{response}");
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 0);

    // A second approval can reuse the reviewed job while it is still queued.
    let other_token = fhir_transfer_token(&a).await?;
    let other = stage_document(&a, other_token, "second-reviewed.json", fixture).await?;
    let (code, response) = a
        .post(
            "alex",
            &format!("/review/{}/accept", other.proposal_id),
            Some(json!({})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{response}");
    assert_eq!(
        a.count(
            "select count(*) from import_transfer where job_id = (
                 select id from job where kind = 'import.fhir_bundle' and state = 'queued'
             )"
        )
        .await?,
        2
    );
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_job_keeps_a_later_retraction_until_explicit_reupload() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};

    ownhealth_ingest_structured::register();
    let a = app().await?;
    let token = fhir_transfer_token(&a).await?;
    let fixture = include_bytes!("../../../../fixtures/fhir/ips-alex.json");
    let filename = "synthetic-fhir.json";
    let (code, upload) = a.upload("alex", &[("profile", "alex")], &[(filename, fixture)]).await?;
    assert_eq!(code, StatusCode::OK, "{upload}");
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let kinds = ["import.fhir_bundle".into()];
    assert!(run_one(&ctx, "core", Some(&kinds)).await?.is_some());
    let doc: uuid::Uuid = sqlx::query_scalar("select id from document")
        .fetch_one(&a.rt.pool)
        .await?;

    let accept_upload = async |token| {
        let queued = stage_document(&a, token, filename, fixture).await?;
        let (code, response) = a
            .post(
                "alex",
                &format!("/review/{}/accept", queued.proposal_id),
                Some(json!({})),
            )
            .await?;
        assert_eq!(code, StatusCode::OK, "{response}");
        anyhow::Ok(())
    };
    accept_upload(token).await?;
    let (code, response) = a
        .post(
            "alex",
            &format!("/documents/{doc}/retract"),
            Some(json!({"reason": "wrong file"})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{response}");
    let old = run_one(&ctx, "core", Some(&kinds)).await?.expect("approved import job");
    assert_eq!(
        a.count("select count(*) from document where status = 'retracted'")
            .await?,
        1,
        "an approval queued before retraction must leave the document retracted"
    );
    assert_eq!(old.payload["document_id"], json!(doc));
    assert_eq!(
        a.count("select count(*) from review_item where status = 'open'")
            .await?,
        0
    );

    accept_upload(fhir_transfer_token(&a).await?).await?;
    let new = run_one(&ctx, "core", Some(&kinds))
        .await?
        .expect("explicit reupload job");
    assert_eq!(new.payload["document_id"], json!(doc));
    let (state, result): (String, serde_json::Value) = sqlx::query_as("select state, result from job where id = $1")
        .bind(new.id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done");
    assert_eq!(result["accepted"], 0, "{result}");
    assert_eq!(result["queued"], 11, "{result}");
    assert_eq!(
        a.count("select count(*) from document where status = 'active'").await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_approval_preserves_staging_while_a_skipped_job_is_running() -> R {
    use ownhealth_core::jobs::{JobContext, claim, complete, run_one};
    use ownhealth_ingest_structured::jobs::import_fhir_job;

    ownhealth_ingest_structured::register();
    let a = app().await?;
    let fixture = include_bytes!("../../../../fixtures/fhir/ips-alex.json");
    let (code, upload) = a
        .upload("alex", &[("profile", "alex")], &[("original.json", fixture)])
        .await?;
    assert_eq!(code, StatusCode::OK, "{upload}");
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let kinds = ["import.fhir_bundle".into()];
    assert!(run_one(&ctx, "core", Some(&kinds)).await?.is_some());
    let doc: uuid::Uuid = sqlx::query_scalar("select id from document")
        .fetch_one(&a.rt.pool)
        .await?;
    let first = stage_document(&a, fhir_transfer_token(&a).await?, "first.json", fixture).await?;
    let (code, response) = a
        .post(
            "alex",
            &format!("/review/{}/accept", first.proposal_id),
            Some(json!({})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{response}");
    let (code, response) = a
        .post(
            "alex",
            &format!("/documents/{doc}/retract"),
            Some(json!({"reason": "wrong file"})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{response}");

    // Run the real worker through its import transaction, then pause before it completes the job.
    let worker = "paused-review-worker";
    let job = claim(&a.rt.pool, "core", worker, Some(&kinds))
        .await?
        .expect("first approval job");
    assert_eq!(job.payload["document_id"], json!(doc));
    let result = import_fhir_job(ctx.clone(), job.clone()).await?.expect("skip summary");
    assert_eq!(result["reasons"]["not_assigned_or_retracted"], json!(1), "{result}");

    let second = stage_document(&a, fhir_transfer_token(&a).await?, "second.json", fixture).await?;
    let accept = format!("/review/{}/accept", second.proposal_id);
    let (code, response) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_eq!(code, StatusCode::CONFLICT, "{response}");
    let (status, review, linked): (String, String, Option<i64>) = sqlx::query_as(
        "select d.status, r.status, t.job_id from document d, import_transfer t
         join review_item r on r.id = t.proposal_id where d.id = $1 and t.id = $2",
    )
    .bind(doc)
    .bind(second.upload_id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!((status.as_str(), review.as_str(), linked), ("retracted", "open", None));
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 1);

    assert!(complete(&a.rt.pool, &job, worker, Some(&result)).await?);
    let (code, response) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_eq!(code, StatusCode::OK, "{response}");
    let retry = run_one(&ctx, "core", Some(&kinds))
        .await?
        .expect("fresh job after retrying approval");
    assert_ne!(retry.id, job.id);
    let result: serde_json::Value = sqlx::query_scalar("select result from job where id = $1")
        .bind(retry.id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(
        (result["accepted"].as_i64(), result["queued"].as_i64()),
        (Some(0), Some(11))
    );
    assert_eq!(a.count("select count(*) from import_transfer_chunk").await?, 0);
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_duplicate_leaves_the_ordinary_reupload_policy_intact() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};

    ownhealth_ingest_structured::register();
    let a = app().await?;
    let fixture = include_bytes!("../../../../fixtures/fhir/ips-alex.json");
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let kinds = ["import.fhir_bundle".into()];
    let upload = async || {
        let (code, body) = a
            .upload("alex", &[("profile", "alex")], &[("ordinary.json", fixture)])
            .await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        let job = run_one(&ctx, "core", Some(&kinds)).await?.expect("ordinary job");
        let result: serde_json::Value = sqlx::query_scalar("select result from job where id = $1")
            .bind(job.id)
            .fetch_one(&a.rt.pool)
            .await?;
        anyhow::Ok(result)
    };
    let original = upload().await?;
    assert_eq!(original["accepted"], json!(9), "{original}");
    let doc: uuid::Uuid = sqlx::query_scalar("select id from document")
        .fetch_one(&a.rt.pool)
        .await?;

    let staged = stage_document(&a, fhir_transfer_token(&a).await?, "reviewed.json", fixture).await?;
    let (code, response) = a
        .post(
            "alex",
            &format!("/review/{}/accept", staged.proposal_id),
            Some(json!({})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{response}");
    let reviewed = run_one(&ctx, "core", Some(&kinds))
        .await?
        .expect("reviewed duplicate job");
    let result: serde_json::Value = sqlx::query_scalar("select result from job where id = $1")
        .bind(reviewed.id)
        .fetch_one(&a.rt.pool)
        .await?;
    let mut repeat = original.clone();
    repeat["reasons"]["already_imported"] = json!(1);
    assert_eq!(result, repeat, "the approved file was imported before");

    let (code, response) = a
        .post(
            "alex",
            &format!("/documents/{doc}/retract"),
            Some(json!({"reason": "wrong file"})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{response}");
    let reuploaded = upload().await?;
    assert_eq!(
        reuploaded, original,
        "an ordinary re-upload still auto-accepts the structured facts"
    );
    let mut conn = a.rt.pool.acquire().await?;
    assert!(!ownhealth_core::documents::reviewed_ingest(&mut conn, doc).await?);
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_unbound_job_preserves_a_document_created_and_retracted_after_approval() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};
    use ownhealth_ingest_structured::jobs::document_for;

    ownhealth_ingest_structured::register();
    let a = app().await?;
    let fixture = include_bytes!("../../../../fixtures/fhir/ips-alex.json");
    let staged = stage_document(&a, fhir_transfer_token(&a).await?, "approved.json", fixture).await?;
    let (code, response) = a
        .post(
            "alex",
            &format!("/review/{}/accept", staged.proposal_id),
            Some(json!({})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{response}");
    assert_eq!(a.count("select count(*) from document").await?, 0);
    let payload: serde_json::Value = sqlx::query_scalar("select payload from job where kind = 'import.fhir_bundle'")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(payload.get("document_id"), Some(&serde_json::Value::Null));

    // Simulate another writer storing these bytes after approval and before the worker starts.
    let mut ordinary = payload.clone();
    ordinary["reviewed_ingest"] = json!(false);
    let mut tx = a.rt.pool.begin().await?;
    let doc = document_for(&mut tx, &a.rt.blobs, &ordinary, "application/fhir+json", "fhir").await?;
    tx.commit().await?;
    let (code, response) = a
        .post(
            "alex",
            &format!("/documents/{doc}/retract"),
            Some(json!({"reason": "wrong file"})),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "{response}");

    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let job = run_one(&ctx, "core", Some(&["import.fhir_bundle".into()]))
        .await?
        .expect("unbound job");
    let result: serde_json::Value = sqlx::query_scalar("select result from job where id = $1")
        .bind(job.id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(result["reasons"]["not_assigned_or_retracted"], json!(1), "{result}");
    assert_eq!(
        a.count("select count(*) from document where status = 'retracted'")
            .await?,
        1
    );
    assert_eq!(
        a.count("select count(*) from review_item where status = 'open'")
            .await?,
        0
    );
    assert_eq!(a.count("select count(*) from document_source").await?, 1);
    Ok(())
}

#[tokio::test]
async fn reviewed_fhir_acceptance_hides_sensitive_facts_and_closed_source_files() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};
    use serde_json::Value;
    use uuid::Uuid;

    ownhealth_ingest_structured::register();
    let a = app().await?;
    sqlx::query(
        "update profile_grant set role = 'caregiver', categories = array['read:records', 'read:labs']
         where profile_id = $1 and user_id = $2",
    )
    .bind(a.family.profile("alex"))
    .bind(a.family.user("sam"))
    .execute(&a.rt.pool)
    .await?;

    let fixture: Value = serde_json::from_slice(include_bytes!("../../../../fixtures/fhir/ips-alex.json"))?;
    let mut entries: Vec<Value> = fixture["entry"]
        .as_array()
        .expect("fixture entries")
        .iter()
        .filter(|e| {
            matches!(
                e["resource"]["id"].as_str(),
                Some("alex-rivera" | "alex-rivera-htn" | "alex-rivera-hba1c")
            )
        })
        .cloned()
        .collect();
    entries.push(json!({"resource": {
        "resourceType": "FamilyMemberHistory", "id": "synthetic-mother", "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MTH"}]},
        "bornDate": "1962",
    }}));
    let ctx = JobContext::new(a.rt.pool.clone(), a.rt.settings.clone(), a.rt.blobs.clone());
    let kinds = ["import.fhir_bundle".into()];
    let tables = ["condition", "observation", "family_member"];
    let mut baseline: Option<(Uuid, Vec<Uuid>, Value, Value, Value)> = None;

    for mode in ["absent", "sensitive", "sensitive-in-order", "closed-source"] {
        if let Some((source, prior, _, _, _)) = &baseline {
            // Isolate each access check. The sensitive rows have no source file.
            let sensitive = mode.starts_with("sensitive");
            let mut tx = a.rt.pool.begin().await?;
            // Set up synthetic historical rows without invoking the immutable-row triggers.
            sqlx::query("set local session_replication_role = replica")
                .execute(&mut *tx)
                .await?;
            for (table, id) in tables.iter().zip(prior) {
                let sql = format!(
                    "update {table} set sensitivity = case when $1 then array['mental_health'] else '{{}}' end
                     where id = $2 returning src_id"
                );
                let src: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                    .bind(sensitive)
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
                sqlx::query("update src set document_id = $1 where id = $2")
                    .bind((!sensitive).then_some(*source))
                    .bind(src)
                    .execute(&mut *tx)
                    .await?;
            }
            if !sensitive {
                sqlx::query("update document set flags = flags || '{\"sensitive\":1}' where id = $1")
                    .bind(source)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        }

        let bytes = serde_json::to_vec(&json!({
            "resourceType": "Bundle", "id": mode, "type": "collection", "entry": entries,
        }))?;
        let staged = stage_document(&a, fhir_transfer_token(&a).await?, "reviewed.json", &bytes).await?;
        let (code, response) = a
            .post(
                "alex",
                &format!("/review/{}/accept", staged.proposal_id),
                Some(json!({})),
            )
            .await?;
        assert_eq!(code, StatusCode::OK, "{mode}: {response}");
        let job = run_one(&ctx, "core", Some(&kinds)).await?.expect("reviewed import job");
        let mut summary: Value = sqlx::query_scalar("select result from job where id = $1")
            .bind(job.id)
            .fetch_one(&a.rt.pool)
            .await?;
        let doc: Uuid = serde_json::from_value(summary["document_id"].clone())?;
        summary["document_id"] = Value::Null;
        // Give the candidates distinct timestamps so the visible order is independent of UUID ties.
        sqlx::query(
            "update review_item set created_at = now() + make_interval(secs => split_part(payload->>'json_pointer', '/', 3)::int)
             where document_id = $1",
        )
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
        let (code, body) = a.get("sam", &format!("/review?profile=alex&document_id={doc}")).await?;
        assert_eq!(code, StatusCode::OK, "{mode}: {body}");
        let counts = json!([body["open"], body["open_by_kind"]]);
        let items = body["items"].as_array().expect("review items");
        let order: Vec<_> = items.iter().map(|item| &item["payload"]["resource_type"]).collect();
        assert_eq!(order, ["Condition", "Observation", "FamilyMemberHistory"]);
        let review_ids: Vec<String> = items
            .iter()
            .map(|item| item["id"].as_str().expect("review item id").to_owned())
            .collect();
        let read: Vec<String> = sqlx::query_scalar(
            "select resource_ids from audit_event where actor_id = $1 and tool = 'review' and action = 'read'
             order by id desc limit 1",
        )
        .bind(a.family.user("sam"))
        .fetch_one(&a.rt.pool)
        .await?;
        assert_eq!(read, review_ids);

        let mut created = Vec::new();
        let mut outcomes = Vec::new();
        // The relative first: a record that keeps a label closes the file, and with it the relatives that still wait.
        let in_order = mode == "sensitive-in-order";
        let mut waiting: Vec<_> = items.iter().zip(tables).collect();
        if !in_order {
            waiting.reverse();
        }
        for (item, table) in waiting {
            assert!(item["payload"]["supersedes"].is_null(), "{mode}: {item}");
            let id = item["id"].as_str().expect("review item id");
            let mut who = "sam";
            if in_order && table != "condition" {
                // The condition kept its label. The result still waits for Sam, and the relative for somebody who may
                // open the file: Sam gets the answer of a card that does not exist.
                let (code, body) = a.get("sam", &format!("/review?profile=alex&document_id={doc}")).await?;
                assert_eq!(code, StatusCode::OK, "{table}: {body}");
                let left = body["items"].as_array().expect("review items");
                let left: Vec<_> = left.iter().map(|item| &item["payload"]["resource_type"]).collect();
                let result = (table == "observation").then(|| json!("Observation"));
                assert_eq!(left, result.iter().collect::<Vec<_>>(), "the cards that Sam still sees");
                if table == "family_member" {
                    let mut refused = Vec::new();
                    for card in [id.to_owned(), Uuid::new_v4().to_string()] {
                        refused.push(
                            a.post("sam", &format!("/review/{card}/accept"), Some(json!({})))
                                .await?,
                        );
                    }
                    assert_eq!(refused[0].0, StatusCode::NOT_FOUND, "{refused:?}");
                    assert_eq!(refused[0], refused[1], "the relative and a card that does not exist");
                    who = "alex";
                }
            }
            let (code, mut response) = a.post(who, &format!("/review/{id}/accept"), Some(json!({}))).await?;
            assert_eq!(code, StatusCode::OK, "{mode}: {response}");
            assert_eq!(response["id"], id);
            let result_ids = response["result_ids"].as_array().expect("result ids");
            let [result] = result_ids.as_slice() else {
                panic!("{mode}: exactly one new {table} expected, got {response}");
            };
            let result: Uuid = serde_json::from_value(result.clone())?;
            let sql = format!(
                "select s.document_id, f.supersedes from {table} f join src s on f.src_id = s.id where f.id = $1"
            );
            let (source, old): (Uuid, Option<Uuid>) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(result)
                .fetch_one(&a.rt.pool)
                .await?;
            assert_eq!((source, old), (doc, None), "{mode}: {table}");
            let audit: Vec<String> = sqlx::query_scalar(
                "select resource_ids from audit_event where actor_id = $1 and action = 'review_accept'
                 order by id desc limit 1",
            )
            .bind(a.family.user(who))
            .fetch_one(&a.rt.pool)
            .await?;
            assert_eq!(audit, [id], "{mode}: {table}");
            created.push(result);
            response["id"] = json!("review item");
            response["result_ids"] = json!(["new fact"]);
            outcomes.push(response);
        }
        if in_order {
            outcomes.reverse();
        } else {
            created.reverse();
        }

        if let Some((_, _, expected_summary, expected_counts, expected_outcomes)) = &baseline {
            assert_eq!(&summary, expected_summary, "{mode}");
            assert_eq!(&counts, expected_counts, "{mode}");
            assert_eq!(&json!(outcomes), expected_outcomes, "{mode}");
            for (table, id) in tables.iter().zip(created) {
                let sql = format!("update {table} set status = 'retracted' where id = $1");
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .bind(id)
                    .execute(&a.rt.pool)
                    .await?;
            }
        } else {
            baseline = Some((doc, created, summary, counts, json!(outcomes)));
        }
    }
    Ok(())
}

async fn fhir_transfer_token(a: &App) -> anyhow::Result<uuid::Uuid> {
    let token = transfer_token(a).await?;
    sqlx::query("update api_token set scopes = scopes || array['read:records'] where id = $1")
        .bind(token)
        .execute(&a.rt.pool)
        .await?;
    Ok(token)
}

/// A removal of the same bytes (a duplicate arrival's, queued while a backup copied) that runs while an
/// upload waits for its locks finds nothing of the upload on disk: the upload lands its file only under
/// its claim, after the locks, which the removal takes too. So the import it queues names a file that
/// exists.
#[tokio::test]
async fn an_upload_lands_its_file_under_its_locks_where_a_queued_removal_cannot_take_it() -> R {
    use ownhealth_core::blobs::{BlobOwner, REMOVE_UPLOAD_JOB};

    let a = app().await?;
    ownhealth_auth::household::register();
    let alex = a.family.profile("alex");
    let owner = BlobOwner::Profile(alex);
    let pdf = glucose_pdf("LN-REMOVED-BEFORE-LOCK");
    let sha = transfer_digest(&pdf);
    // a write that holds Alex's profile row: the upload waits for it before it lands its file
    let mut blocker = a.rt.pool.begin().await?;
    sqlx::query("select id from profile where id = $1 for no key update")
        .bind(alex)
        .execute(&mut *blocker)
        .await?;
    let blocker_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let race = async {
        transfer_lock_waiter(&a.rt.pool, blocker_pid).await?;
        anyhow::ensure!(
            !a.rt.blobs.exists(owner, &sha),
            "the upload landed its file before its locks"
        );
        let mut conn = a.rt.pool.acquire().await?;
        let payload = json!({"household_id": a.family.household_id, "profile_id": alex, "blob": sha});
        ownhealth_core::jobs::enqueue(&mut conn, REMOVE_UPLOAD_JOB, &payload, Default::default()).await?;
        let kinds = [REMOVE_UPLOAD_JOB.to_string()];
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
        blocker.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let files: &[(&str, &[u8])] = &[("synthetic.pdf", &pdf)];
    let (uploaded, raced) = tokio::join!(a.upload("alex", &[("profile", "alex")], files), race);
    raced?;
    let (s, v) = uploaded?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"][0]["sha256"], json!(sha));
    assert!(
        a.rt.blobs.exists(owner, &sha),
        "the upload queued an import of a file a removal took"
    );
    Ok(())
}

/// A request that waits for another approval's verification of the same proposal holds no database
/// connection while it waits, so a burst of them cannot take the whole pool.
#[tokio::test]
async fn staged_approval_waiting_for_its_turn_holds_no_connection() -> R {
    use ownhealth_core::documents::import_transfer::approvals_waiting_to_verify;
    use ownhealth_core::lock_set::{BlobMode, lock_blob};

    let a = app().await?;
    sqlx::query(
        "update profile_grant set role = 'caregiver', categories = array['read:labs']
         where profile_id = $1 and user_id = $2",
    )
    .bind(a.family.profile("alex"))
    .bind(a.family.user("sam"))
    .execute(&a.rt.pool)
    .await?;
    let pdf = glucose_pdf("LN-VERIFY-TURN-CONNECTION");
    let queued = stage_document(&a, transfer_token(&a).await?, "synthetic.pdf", &pdf).await?;
    let mut gate = a.rt.pool.begin().await?;
    lock_blob(
        &mut gate,
        a.family.profile("alex"),
        &transfer_digest(&pdf),
        BlobMode::Exclusive,
    )
    .await?;
    let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    let pool = a.rt.pool.clone();
    let in_use = move || pool.size() as usize - pool.num_idle();
    let accept = format!("/review/{}/accept", queued.proposal_id);
    let approve = |who| a.post(who, &accept, Some(json!({})));
    let second = async {
        let mut gate = Some(gate);
        let raced = async {
            transfer_lock_waiter(&a.rt.pool, gate_pid).await?;
            // the first approval verifies, held at the gate; what it and the gate hold stays as it is
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let before = in_use();
            let watch = async {
                tokio::time::timeout(std::time::Duration::from_secs(15), async {
                    while approvals_waiting_to_verify(queued.proposal_id) != 1 {
                        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                    }
                })
                .await
                .map_err(|_| anyhow::anyhow!("the second approval did not wait for the first"))?;
                // a connection the waiting request gave back may take a moment to return to the pool
                let mut held = in_use();
                for _ in 0..100 {
                    if held <= before {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    held = in_use();
                }
                let extra = held.saturating_sub(before);
                open_gate(&mut gate).await?;
                anyhow::ensure!(
                    extra == 0,
                    "the approval waiting for its turn held {extra} connection(s)"
                );
                Ok::<_, anyhow::Error>(())
            };
            let (second, watched) = tokio::join!(approve("sam"), watch);
            watched?;
            second
        }
        .await;
        open_gate(&mut gate).await?;
        raced
    };
    let (first, second) = tokio::join!(approve("alex"), second);
    let (status, body) = first?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(second?, (status, body));
    Ok(())
}

/// An upload holds one connection at a time: its files' hold commits before its filing transaction
/// opens, so a pool with one connection left still files it.
#[tokio::test]
async fn an_upload_files_on_a_pool_of_one_connection() -> R {
    let mut a = app().await?;
    a.on_one_connection().await?;
    let pdf = glucose_pdf("LN-ONE-CONN");
    let (s, v) = a.upload("alex", &[("profile", "alex")], &[("one.pdf", &pdf)]).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"][0]["kind"], "pdf", "{v}");
    Ok(())
}

/// The job list shows imports: a file's hold (an internal job that removes the file of a request that
/// never commits) takes none of the newest places, so a short list still shows the newest import.
#[tokio::test]
async fn the_job_list_leaves_out_the_holds_of_files() -> R {
    let a = app().await?;
    let (s, v) = a
        .upload(
            "alex",
            &[("profile", "alex")],
            &[("labnorte.pdf", &glucose_pdf("LN-HOLDS"))],
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let job = v["items"][0]["job_id"].as_i64().unwrap_or_default();
    // a later request of Alex's holds a file, and its hold is the newest job of the profile
    let mut c = a.conn().await?;
    let sha = "ab".repeat(32);
    let _hold = ownhealth_core::blobs::hold_request_files(
        &mut c,
        a.family.household_id,
        a.family.profile("alex"),
        &[sha.as_str()],
    )
    .await?;
    let (s, jobs) = a.get("alex", "/jobs?limit=1").await?;
    assert_eq!(s, StatusCode::OK, "{jobs}");
    assert_eq!(jobs["jobs"][0]["id"], json!(job), "{jobs}");
    assert_eq!(jobs["jobs"][0]["kind"], "import.pdf", "{jobs}");
    Ok(())
}

/// A reviewed daily CSV publishes its original only with the approval, as every reviewed upload
/// does: an approval that fails to commit leaves no file.
#[tokio::test]
async fn reviewed_daily_csv_commit_failure_leaves_no_original() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::import_transfer::{
        BeginImport, DocumentFormat, ImportKind, TransferAccess, append, begin_document, queue,
    };

    let a = app().await?;
    let csv = concat!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n",
        "2026-03-29,steps,sum,560,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,0.25,18,false\n",
    )
    .as_bytes();
    let sha = transfer_digest(csv);
    let token = {
        let mut conn = a.rt.pool.acquire().await?;
        ownhealth_auth::tokens::create_token(
            &mut conn,
            &ownhealth_auth::tokens::TokenIn {
                user_id: a.family.user("alex"),
                label: "Synthetic daily token",
                profile_ids: vec![a.family.profile("alex")],
                scopes: vec!["write:propose".into(), "read:wearables".into()],
                default_profile: None,
                days: 30,
                identity_mode: "full",
                lang: "en",
                units: "si",
            },
        )
        .await?
        .id
    };
    let mut tx = a.rt.pool.begin().await?;
    let access = TransferAccess::for_mcp_token(&mut tx, token, a.family.profile("alex")).await?;
    let staged = begin_document(
        &mut tx,
        &a.rt.blobs,
        &access,
        BeginImport {
            kind: ImportKind::WearableDerivedImport,
            filename: "synthetic-steps.csv",
            bytes: csv.len() as i64,
            sha256: &sha,
            timezone: None,
        },
        DocumentFormat::WearableDailyCsv,
    )
    .await?;
    append(&mut tx, &a.rt.blobs, &access, staged.upload_id, 0, csv).await?;
    let queued = queue(&mut tx, &a.rt.blobs, &access, staged.upload_id).await?;
    tx.commit().await?;
    let (gate, _) = fail_staged_approval_commit(&a).await?;
    gate.rollback().await?;
    let (status, body) = a
        .post(
            "alex",
            &format!("/review/{}/accept", queued.proposal_id),
            Some(json!({})),
        )
        .await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(a.count("select count(*) from document").await?, 0);
    assert_eq!(a.count("select count(*) from wearable_derivation").await?, 0);
    let owner = BlobOwner::Profile(a.family.profile("alex"));
    assert!(!a.rt.blobs.exists(owner, &sha), "the rolled-back approval left the CSV");
    Ok(())
}

/// Issue 635: neither the log page nor the archive tells whether an accepted upload repeated a file that the proposer
/// may not see. Such an upload becomes no document and no job, so its entry stores fewer ids than one of a new file.
#[tokio::test]
async fn the_log_does_not_tell_an_accepted_hidden_duplicate_from_a_new_file() -> R {
    let a = app().await?;
    let hidden = glucose_pdf("LN-HIDDEN-DUPLICATE");
    let new = glucose_pdf("LN-VISIBLE-ORDINARY");
    let (code, upload) = a
        .upload("alex", &[("profile", "alex")], &[("synthetic.pdf", &hidden)])
        .await?;
    assert_eq!(code, StatusCode::OK, "{upload}");
    sqlx::query("update document set doc_type = 'lab_report', flags = '{\"sensitive\": 1}'")
        .execute(&a.rt.pool)
        .await?;
    let token = transfer_token(&a).await?;
    let mut sent = Vec::new();
    for pdf in [&hidden, &new] {
        let item = stage_document(&a, token, "synthetic.pdf", pdf).await?.proposal_id;
        let (code, result) = a
            .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
            .await?;
        assert_eq!(code, StatusCode::OK, "{result}");
        sent.push(item);
    }

    // the stored log names the new document and its job, the shown log and the archive do not (#635)
    let stored: Vec<i32> = sqlx::query_scalar(
        "select cardinality(resource_ids) from audit_event \
         where action = 'mcp_change_apply' and resource_type = 'import_transfer' order by id",
    )
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(stored, [2, 4]);
    let (code, log) = a.get("alex", "/audit?profile=alex&limit=500").await?;
    assert_eq!(code, StatusCode::OK, "{log}");
    let mut on_page = log["items"].as_array().cloned().unwrap_or_default();
    on_page.reverse();
    let request = Request::post("/profiles/alex/export")
        .header(header::COOKIE, a.cookie("alex").await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"fmt": "zip"}).to_string()))?;
    let (code, _, zip) = a.send_raw(request).await?;
    assert_eq!(code, StatusCode::OK);
    let files = ownhealth_auth::testing::unzip(&zip)?;
    let raw = files
        .iter()
        .find(|(name, _)| name.ends_with("audit_event.ndjson"))
        .map(|(_, body)| String::from_utf8_lossy(body).into_owned())
        .unwrap_or_default();
    let mut in_zip = Vec::new();
    for line in raw.lines() {
        in_zip.push(serde_json::from_str::<serde_json::Value>(line)?);
    }
    in_zip.sort_by_key(|entry| entry["id"].as_i64());
    for (view, entries) in [("page", on_page), ("archive", in_zip)] {
        let about: Vec<_> = entries
            .iter()
            .filter(|e| e["action"] == "mcp_change_apply" && e["resource_type"] == "import_transfer")
            .map(|e| e["resource_ids"].as_array().cloned().unwrap_or_default())
            .collect();
        assert_eq!(about.len(), 2, "{view}");
        for (ids, proposal) in about.iter().zip(&sent) {
            assert_eq!(
                ids.len(),
                2,
                "the {view} tells which upload was a hidden duplicate: {about:?}"
            );
            assert_eq!(ids[1], json!(proposal), "{view}");
        }
    }
    Ok(())
}

/// Runs the queued PDF imports, and fails unless `job` is one that ended well.
async fn pdf_import_ends(a: &App, job: i64) -> R {
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&["import.pdf".to_string()])).await?;
    let state: String = sqlx::query_scalar("select state from job where id = $1")
        .bind(job)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done");
    Ok(())
}

/// Imports a report of Carmen's of 5 May with these results (name, value, unit, range) by a job. Returns the document
/// and the job.
async fn carmen_report(a: &App, report_id: &str, results: &[[&str; 4]]) -> anyhow::Result<(uuid::Uuid, i64)> {
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::jobs::{EnqueueOptions, enqueue};
    let carmen = a.family.profile("carmen");
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id,
        pages: vec![
            results
                .iter()
                .map(|[name, value, unit, range]| LabRow::new(name, value, unit, range))
                .collect(),
        ],
    });
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(carmen), &pdf)?;
    let mut tx = a.rt.pool.begin().await?;
    let new = NewDocument::upload(
        a.family.household_id,
        Some(carmen),
        &sha,
        "application/pdf",
        pdf.len() as i64,
    );
    let doc = create_document(&mut tx, &new).await?.id;
    let payload = json!({"document_id": doc, "profile_id": carmen, "filename": "report"});
    let job = enqueue(&mut tx, "import.pdf", &payload, EnqueueOptions::default()).await?;
    tx.commit().await?;
    let job = job.ok_or_else(|| anyhow::anyhow!("no job was queued"))?;
    pdf_import_ends(a, job).await?;
    Ok((doc, job))
}

/// Moves `doc` to the profile of `slug` and runs the import the move queues. Returns its job.
async fn move_and_read(a: &App, doc: uuid::Uuid, slug: &str) -> anyhow::Result<i64> {
    let mut tx = a.rt.pool.begin().await?;
    let (to, by) = (a.family.profile(slug), a.family.user("alex"));
    let job = ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &a.rt.blobs, doc, to, by, None).await?;
    tx.commit().await?;
    let job = job.ok_or_else(|| anyhow::anyhow!("the move queued no import"))?;
    pdf_import_ends(a, job).await?;
    Ok(job)
}

/// A report changes one result of each of two earlier reports, and is read twice: it went to another profile and came
/// back, which dismissed the cards of the first reading. Once one of the earlier reports has left, each import counts
/// the one change it found there itself, so its total stays the number of its rows, and the change that still shows
/// counts as waiting.
#[tokio::test]
async fn each_import_of_a_document_counts_only_its_own_changes_of_a_file_that_left() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    sqlx::query(
        "update profile_grant set categories = '{read:summary,read:labs,read:sensitive}' \
         where user_id = $1 and profile_id = $2",
    )
    .bind(a.family.user("alex"))
    .bind(a.family.profile("carmen"))
    .execute(&a.rt.pool)
    .await?;
    let (glucose, creatinine) = (["mg/dL", "70 - 110"], ["mg/dL", "0,70 - 1,30"]);
    let row = |name, value, [unit, range]: [&'static str; 2]| [name, value, unit, range];
    // a report is compared with one earlier report for its ordinary results and with one for its sensitive ones
    let (stays, _) = carmen_report(&a, "LN-CR-1", &[row("Creatinina", "0,95", creatinine)]).await?;
    let (leaves, _) = carmen_report(&a, "LN-CR-2", &[row("Glucosa", "92", glucose)]).await?;
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    let marked = sqlx::query("update observation set sensitivity = '{mental_health}' where document_id = $1")
        .bind(leaves)
        .execute(&mut *tx)
        .await?;
    assert_eq!(marked.rows_affected(), 1);
    sqlx::query("update document set flags = flags - 'sample_hash' where id = any($1)")
        .bind([stays, leaves])
        .execute(&mut *tx)
        .await?;
    // without fingerprints no report counts as "probably the same", which would add an item of its own
    sqlx::query("update document_page set phash = null, text_simhash = null where document_id = any($1)")
        .bind([stays, leaves])
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let changed = [row("Glucosa", "95", glucose), row("Creatinina", "0,85", creatinine)];
    let (doc, first) = carmen_report(&a, "LN-CR-3", &changed).await?;
    move_and_read(&a, doc, "lucia").await?;
    let second = move_and_read(&a, doc, "carmen").await?;
    let counts = async || -> anyhow::Result<Vec<[i64; 3]>> {
        let mut out = Vec::new();
        for job in [first, second] {
            let (s, v) = a.get("alex", &format!("/jobs?ids={job}")).await?;
            assert_eq!(s, StatusCode::OK, "{v}");
            let result = &v["jobs"][0]["result"];
            out.push(["accepted", "queued", "skipped"].map(|key| result[key].as_i64().unwrap_or(-1)));
        }
        Ok(out)
    };
    let cards = async || -> anyhow::Result<usize> {
        let (s, v) = a
            .get("alex", &format!("/review?profile=carmen&document_id={doc}"))
            .await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        Ok(v["items"].as_array().map_or(0, Vec::len))
    };
    let written: Vec<(String, i64)> = sqlx::query_as(
        "select status, count(*) from review_item where document_id = $1 and kind = 'amended_report' \
         group by status order by status",
    )
    .bind(doc)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(written, [("dismissed".to_string(), 2), ("open".to_string(), 2)]);
    assert_eq!(
        (counts().await?, cards().await?),
        (vec![[0, 2, 0]; 2], 2),
        "both files are here"
    );

    move_and_read(&a, leaves, "lucia").await?;
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("lucia"))
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(
        (counts().await?, cards().await?),
        (vec![[1, 1, 0]; 2], 1),
        "one has left"
    );
    Ok(())
}
