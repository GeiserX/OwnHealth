//! Lane B routes (`tests/pdf/test_pdf_api.py`, `test_pdf_reupload.py`): the document vault REST API,
//! each test on its own throwaway database as a browser session.
//!
//! The report is a 3-page LabNorte report from the demo PDF writer, imported with lane A's
//! normalizer (the system as it ships); lane B's own tests cover the stand-in.

use std::sync::Arc;

use axum::body::Body;
use http::{Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_auth::tokens::{TokenIn, create_token, verify_token};
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, StoredFile, create_document, dispatch_upload};
use ownhealth_core::jobs::{JobContext, run_one};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

struct App {
    _db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    fam: Family,
}

async fn app() -> anyhow::Result<App> {
    ownhealth_ingest_pdf::register();
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    Ok(App {
        _db: db,
        _dir: dir,
        rt,
        fam,
    })
}

/// Alex's LabNorte report: 3 pages, one result still pending.
fn labnorte() -> Vec<u8> {
    let page1 = vec![
        LabRow::new("Hemoglobina", "14,2", "g/dL", "13,5 - 17,5"),
        LabRow::new("Hematocrito", "43,1", "%", "40,0 - 52,0"),
        LabRow::new("Leucocitos", "6,4", "x10^3/µL", "4,0 - 11,0"),
    ];
    let page2 = vec![
        LabRow::new("Glucosa", "92", "mg/dL", "70 - 110"),
        LabRow::new("Creatinina", "0,95", "mg/dL", "0,70 - 1,30"),
        LabRow::new("Vitamina D (25-OH)", "Pendiente", "", ""),
    ];
    let page3 = vec![
        LabRow::new("Colesterol total", "182", "mg/dL", "< 200"),
        LabRow::new("Triglicéridos", "160", "mg/dL", "< 150").flagged("H"),
    ];
    lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe de resultados de laboratorio",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-20260914-AL1",
        pages: vec![page1, page2, page3],
    })
    .0
}

/// The LabNorte report imported for Alex, committed, its files sealed under his key; returns the
/// document id.
async fn imported(a: &App) -> anyhow::Result<Uuid> {
    let pdf = labnorte();
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(a.fam.profile("alex")), &pdf)?;
    let mut tx = a.rt.pool.begin().await?;
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("LabNorte_2026-09-14.pdf"),
            ..NewDocument::upload(
                a.fam.household_id,
                Some(a.fam.profile("alex")),
                &sha,
                "application/pdf",
                pdf.len() as i64,
            )
        },
    )
    .await?
    .id;
    let s = ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, doc, false).await?;
    tx.commit().await?;
    assert!(s.accepted >= 7, "{}", s.to_value());
    Ok(doc)
}

async fn cookie(a: &App, who: &str) -> anyhow::Result<String> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.fam.user(who), None, None, "passkey").await?;
    Ok(format!("{COOKIE}={secret}"))
}

struct Answer {
    status: StatusCode,
    headers: http::HeaderMap,
    bytes: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }
}

async fn send(a: &App, req: Request<Body>) -> anyhow::Result<Answer> {
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let (status, headers) = (res.status(), res.headers().clone());
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 26).await?.to_vec();
    Ok(Answer { status, headers, bytes })
}

async fn get(a: &App, who: &str, uri: &str) -> anyhow::Result<Answer> {
    let req = Request::get(uri)
        .header(header::COOKIE, cookie(a, who).await?)
        .body(Body::empty())?;
    send(a, req).await
}

async fn post(a: &App, who: &str, uri: &str, body: Value) -> anyhow::Result<Answer> {
    let req = Request::post(uri)
        .header(header::COOKIE, cookie(a, who).await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))?;
    send(a, req).await
}

async fn audits(a: &App, tool: &str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar("select count(*) from audit_event where tool = $1")
        .bind(tool)
        .fetch_one(&a.rt.pool)
        .await?)
}

#[tokio::test]
async fn list_search_and_detail() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let tool = "GET /api/profiles/{p}/documents";
    let before = audits(&a, tool).await?;
    let r = get(&a, "alex", "/profiles/alex/documents").await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    let items = r.json()["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        items.iter().map(|i| i["id"].clone()).collect::<Vec<_>>(),
        [json!(doc.to_string())]
    );
    let item = &items[0];
    assert_eq!(
        item["filename"],
        json!({"trust": "untrusted_text", "origin": "filename", "text": "LabNorte_2026-09-14.pdf"})
    );
    assert_eq!(
        (
            &item["doc_type"],
            &item["provider_name"],
            &item["pages"],
            &item["status"]
        ),
        (&json!("lab_report"), &json!("LabNorte"), &json!(3), &json!("active"))
    );
    assert!(item["flags"].get("metadata_text").is_none());
    let hit = get(&a, "alex", "/profiles/alex/documents?q=hemoglobina").await?.json()["items"].clone();
    assert_eq!(hit.as_array().map_or(0, Vec::len), 1, "{hit}");
    assert_eq!(hit[0]["snippet"]["trust"], "untrusted_text");
    assert!(
        hit[0]["snippet"]["text"].as_str().is_some_and(|t| t.contains("<b>")),
        "{hit}"
    );
    // the snippet comes from the page that matches (Glucosa is on page 2), not from page 1
    let hit = get(&a, "alex", "/profiles/alex/documents?q=glucosa").await?.json()["items"].clone();
    assert!(
        hit[0]["snippet"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("<b>Glucosa</b>")),
        "{hit}"
    );
    let miss = get(&a, "alex", "/profiles/alex/documents?q=colonoscopia").await?.json();
    assert_eq!(miss["items"], json!([]));
    assert_eq!(audits(&a, tool).await?, before + 4);

    let detail = get(&a, "alex", &format!("/documents/{doc}")).await?.json();
    let pages: Vec<Value> = detail["pages_info"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| p["page_no"].clone())
        .collect();
    assert_eq!(pages, [json!(1), json!(2), json!(3)]);
    assert_eq!(detail["mime"], "application/pdf");
    assert_eq!(detail["expected_tests"][0]["reason"]["text"], "Pendiente");
    assert_eq!(detail["expected_tests"][0]["printed_name"]["trust"], "untrusted_text");

    let too_long = get(&a, "alex", &format!("/profiles/alex/documents?q={}", "x".repeat(201))).await?;
    assert_eq!(too_long.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(too_long.json()["detail"][0]["type"], "string_too_long");
    Ok(())
}

#[tokio::test]
async fn file_page_png_and_words() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let f = get(&a, "alex", &format!("/documents/{doc}/file")).await?;
    assert_eq!(f.status, StatusCode::OK);
    assert!(f.bytes.starts_with(b"%PDF"));
    assert_eq!(f.headers[header::CONTENT_SECURITY_POLICY], "sandbox");
    assert_eq!(f.headers[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(f.headers[header::CONTENT_DISPOSITION], "inline");
    let png = get(&a, "alex", &format!("/documents/{doc}/pages/2.png?scale=1")).await?;
    assert_eq!(png.status, StatusCode::OK);
    assert!(png.bytes.starts_with(b"\x89PNG"));
    assert_eq!(png.headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(
        get(&a, "alex", &format!("/documents/{doc}/pages/4.png")).await?.status,
        StatusCode::NOT_FOUND
    );
    let bad = get(&a, "alex", &format!("/documents/{doc}/pages/1.png?scale=9")).await?;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    let words = get(&a, "alex", &format!("/documents/{doc}/pages/1/words"))
        .await?
        .json();
    assert_eq!(words["trust"], "untrusted_text");
    assert!(
        words["words"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|w| w["text"] == "LabNorte")
    );
    assert_eq!(
        get(&a, "alex", &format!("/documents/{doc}/pages/9/words"))
            .await?
            .status,
        StatusCode::NOT_FOUND
    );
    Ok(())
}

/// A PAT never reaches REST (`Caller` refuses it), so the scope rules are checked on the functions
/// the routes call, with the principal a token resolves to.
#[tokio::test]
async fn tokens_need_their_scopes_and_other_households_see_nothing() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let mut c = a.rt.pool.acquire().await?;
    let token = create_token(
        &mut c,
        &TokenIn {
            user_id: a.fam.user("alex"),
            label: "labs",
            profile_ids: vec![a.fam.profile("alex")],
            scopes: vec!["read:summary".into(), "read:labs".into()],
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "es",
            units: "si",
        },
    )
    .await?;
    let p = verify_token(&mut c, &token.plaintext).await?.expect("a valid token");
    let stranger = create_rivera_family(&mut c, "Strangers").await?;
    use ownhealth_api::routes::documents::{list_for, visible_document, words_for};
    assert!(visible_document(&mut c, &p, doc, None, false).await.is_ok());
    let err = words_for(&mut c, &a.rt.blobs, &p, doc, 1).await.expect_err("refused");
    assert_eq!(
        (err.status, err.code.as_str()),
        (StatusCode::FORBIDDEN, "insufficient_scope")
    );
    // without read:documents_text a search matches filenames only, and returns no snippet
    let list = async |c: &mut sqlx::PgConnection, q: &str| -> anyhow::Result<Value> {
        list_for(c, &p, "alex", Some(q), None, 100, false)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))
    };
    assert_eq!(list(&mut c, "hemoglobina").await?["items"], json!([]));
    let by_name = list(&mut c, "LabNorte_2026").await?;
    assert_eq!(by_name["items"][0]["snippet"], Value::Null);
    drop(c);
    let other_cookie = {
        let mut c = a.rt.pool.acquire().await?;
        let secret = create_session(&mut c, stranger.user("alex"), None, None, "passkey").await?;
        format!("{COOKIE}={secret}")
    };
    for url in [
        format!("/documents/{doc}"),
        format!("/documents/{doc}/file"),
        format!("/documents/{doc}/pages/1.png"),
    ] {
        let req = Request::get(&url)
            .header(header::COOKIE, &other_cookie)
            .body(Body::empty())?;
        assert_eq!(send(&a, req).await?.status, StatusCode::NOT_FOUND, "{url}");
    }
    Ok(())
}

#[tokio::test]
async fn a_legacy_gadgetbridge_peer_requires_confirmation_before_losing_readings() -> R {
    let a = app().await?;
    let profile = a.fam.profile("alex");
    let mut c = a.rt.pool.acquire().await?;
    let mut ids = Vec::new();
    for bytes in [b"older".as_slice(), b"newer".as_slice()] {
        let sha =
            a.rt.blobs
                .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile), bytes)?;
        let doc = create_document(
            &mut c,
            &NewDocument {
                doc_type: Some("wearables"),
                ..NewDocument::upload(
                    a.fam.household_id,
                    Some(profile),
                    &sha,
                    "application/vnd.sqlite3",
                    bytes.len() as i64,
                )
            },
        )
        .await?;
        let summary = json!({"import":{"accepted":1},"gadgetbridge":{"samples":1}});
        sqlx::query("update document set flags = $2 where id = $1")
            .bind(doc.id)
            .bind(summary)
            .execute(&mut *c)
            .await?;
        ids.push(doc.id);
    }
    let newer = ids[1];
    sqlx::query("with s as (insert into wearable_source (profile_id, provider, device) values ($1, 'gadgetbridge', 'Band') returning id)
                 insert into wearable_sample (profile_id, metric, t, v, source_id, document_id)
                 select $1, 'hr_resting', now(), 58, id, $2 from s")
        .bind(profile).bind(newer).execute(&mut *c).await?;
    drop(c);
    let path = format!("/documents/{newer}/retract");
    let r = post(&a, "alex", &path, json!({"reason":"wrong file"})).await?;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.json());
    assert_eq!(r.json()["detail"]["code"], "gadgetbridge_recovery_unverified");
    let intact: bool = sqlx::query_scalar(
        "select exists (select 1 from wearable_sample s join document d on d.id = s.document_id
        where d.id = $1 and d.status = 'active' and d.flags ? 'import')",
    )
    .bind(newer)
    .fetch_one(&a.rt.pool)
    .await?;
    assert!(intact);
    let r = post(
        &a,
        "alex",
        &path,
        json!({"reason":"wrong file", "accept_unverified_recovery": true}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    assert_eq!(r.json()["deleted_wearable_samples"], 1);
    Ok(())
}

#[tokio::test]
async fn reassigning_a_gadgetbridge_export_with_an_unverified_peer_requires_confirmation() -> R {
    let a = app().await?;
    let profile = a.fam.profile("alex");
    let mut c = a.rt.pool.acquire().await?;
    let mut ids = Vec::new();
    for bytes in [b"older-move".as_slice(), b"newer-move".as_slice()] {
        let sha =
            a.rt.blobs
                .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile), bytes)?;
        let doc = create_document(
            &mut c,
            &NewDocument {
                doc_type: Some("wearables"),
                ..NewDocument::upload(
                    a.fam.household_id,
                    Some(profile),
                    &sha,
                    "application/vnd.sqlite3",
                    bytes.len() as i64,
                )
            },
        )
        .await?;
        let summary = json!({"import":{"accepted":1},"gadgetbridge":{"samples":1}});
        sqlx::query("update document set flags = $2 where id = $1")
            .bind(doc.id)
            .bind(summary)
            .execute(&mut *c)
            .await?;
        ids.push(doc.id);
    }
    let newer = ids[1];
    sqlx::query(
        "with s as (insert into wearable_source (profile_id, provider, device) values ($1, 'gadgetbridge', 'Band') returning id)
         insert into wearable_sample (profile_id, metric, t, v, source_id, document_id)
         select $1, 'hr_resting', now(), 58, id, $2 from s",
    )
    .bind(profile)
    .bind(newer)
    .execute(&mut *c)
    .await?;
    drop(c);

    let path = format!("/documents/{newer}/assign");
    let r = post(&a, "alex", &path, json!({"profile": "carmen"})).await?;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.json());
    assert_eq!(r.json()["detail"]["code"], "gadgetbridge_recovery_unverified");
    let still_on_alex: bool = sqlx::query_scalar(
        "select exists (select 1 from wearable_sample s join document d on d.id = s.document_id
         where d.id = $1 and d.profile_id = $2 and d.status = 'active')",
    )
    .bind(newer)
    .bind(profile)
    .fetch_one(&a.rt.pool)
    .await?;
    assert!(still_on_alex);

    let r = post(
        &a,
        "alex",
        &path,
        json!({"profile": "carmen", "accept_unverified_recovery": true}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    assert_eq!(r.json()["profile"], "carmen");
    Ok(())
}

#[tokio::test]
async fn a_replayed_mixed_gadgetbridge_peer_still_warns_later_retractions() -> R {
    let a = app().await?;
    let profile = a.fam.profile("alex");
    let mut c = a.rt.pool.acquire().await?;
    let mut ids = Vec::new();
    for (bytes, summary) in [
        (
            b"mixed-replayed".as_slice(),
            json!({"import":{"skipped":2,"reasons":{"several_people":2}}}),
        ),
        (
            b"clean-later".as_slice(),
            json!({"import":{"accepted":1},"gadgetbridge":{"samples":1,"user_check_passed":true}}),
        ),
    ] {
        let sha =
            a.rt.blobs
                .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile), bytes)?;
        let doc = create_document(
            &mut c,
            &NewDocument {
                doc_type: Some("wearables"),
                ..NewDocument::upload(
                    a.fam.household_id,
                    Some(profile),
                    &sha,
                    "application/vnd.sqlite3",
                    bytes.len() as i64,
                )
            },
        )
        .await?;
        sqlx::query("update document set flags = $2 where id = $1")
            .bind(doc.id)
            .bind(summary)
            .execute(&mut *c)
            .await?;
        ids.push(doc.id);
    }
    let clean = ids[1];
    sqlx::query(
        "with s as (insert into wearable_source (profile_id, provider, device) values ($1, 'gadgetbridge', 'Band') returning id)
         insert into wearable_sample (profile_id, metric, t, v, source_id, document_id)
         select $1, 'hr_resting', now(), 60, id, $2 from s",
    )
    .bind(profile)
    .bind(clean)
    .execute(&mut *c)
    .await?;
    drop(c);

    let path = format!("/documents/{clean}/retract");
    let r = post(&a, "alex", &path, json!({"reason": "wrong file"})).await?;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.json());
    assert_eq!(r.json()["detail"]["code"], "gadgetbridge_recovery_unverified");

    let r = post(
        &a,
        "alex",
        &path,
        json!({"reason": "wrong file", "accept_unverified_recovery": true}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    assert_eq!(r.json()["deleted_wearable_samples"], 1);
    Ok(())
}

#[tokio::test]
async fn assign_and_retract() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    // how many of each profile's sealed files the store holds
    let sealed = |p: Uuid| -> anyhow::Result<usize> {
        let prefix = format!("{}/", p.simple());
        let files = ownhealth_core::blobs::tree_files(&a.rt.settings.blobs_path())?;
        Ok(files.keys().filter(|k| k.starts_with(&prefix)).count())
    };
    let (alex, lucia) = (a.fam.profile("alex"), a.fam.profile("lucia"));
    let before = sealed(alex)?;
    assert!(before > 1, "the report and its page layers, sealed for Alex");
    assert_eq!(sealed(lucia)?, 0);
    let r = post(
        &a,
        "alex",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    assert_eq!(r.json()["profile"], "lucia");
    assert!(r.json()["job_id"].as_i64().is_some());
    let owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, Some(lucia));
    // the files moved to Lucía's key, and none stays under Alex's once the queued removal ran
    assert_eq!(sealed(lucia)?, before);
    drop_moved(&a).await?;
    assert_eq!((sealed(alex)?, sealed(lucia)?), (0, before));
    let f = get(&a, "alex", &format!("/documents/{doc}/file")).await?;
    assert_eq!(f.status, StatusCode::OK);
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    // the store checks the sha256 of every copy it writes, so these are the report's own bytes
    let theirs =
        a.rt.blobs
            .get_bytes(ownhealth_core::blobs::BlobOwner::Profile(lucia), &sha)?;
    assert!(!theirs.is_empty() && f.bytes == theirs);
    let current: i64 =
        sqlx::query_scalar("select count(*) from observation where document_id = $1 and status = 'current'")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(current, 0);
    let missing = post(&a, "alex", &format!("/documents/{doc}/assign"), json!({})).await?;
    assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
    // Sam, Lucía's guardian: a blank reason is refused
    let blank = post(&a, "sam", &format!("/documents/{doc}/retract"), json!({"reason": " "})).await?;
    assert_eq!(blank.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", blank.json());
    let r = post(
        &a,
        "alex",
        &format!("/documents/{doc}/retract"),
        json!({"reason": "wrong patient"}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    assert_eq!(r.json()["status"], "retracted");
    let again = post(
        &a,
        "alex",
        &format!("/documents/{doc}/retract"),
        json!({"reason": "again"}),
    )
    .await?;
    assert_eq!(again.status, StatusCode::CONFLICT);
    Ok(())
}

/// Corrects a glucose result by hand: (new observation, its source).
async fn edit(a: &App, profile: &str, id: Uuid, value: &str, reason: &str) -> anyhow::Result<(Uuid, String)> {
    let r = post(
        a,
        "alex",
        &format!("/profiles/{profile}/manual-observations"),
        json!({"name": "Glucosa", "value": value, "unit": "mg/dL", "date": "2026-09-14",
               "corrects": id, "reason": reason}),
    )
    .await?;
    let saved = r.json();
    anyhow::ensure!(r.status == StatusCode::CREATED, "{saved}");
    Ok((
        saved["id"].as_str().unwrap_or_default().parse()?,
        saved["src"].as_str().unwrap_or_default().to_string(),
    ))
}

/// A report moved to another profile after a result of it was corrected twice: a reader of both
/// profiles still reaches the printed row, and one who may not read the new profile gets neither
/// the page nor the value it printed.
#[tokio::test]
async fn a_corrected_value_reaches_its_printed_row_after_the_file_moves() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation, get_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let doc = imported(&a).await?;
    let (alex, lucia) = (a.fam.profile("alex"), a.fam.profile("lucia"));
    let (first, printed_src): (Uuid, String) = sqlx::query_as(
        "select id, src_id from observation where document_id = $1 and printed_name = 'Glucosa' and status = 'current'",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    let (second, _) = edit(&a, "alex", first, "93", "misread").await?;
    let (_, src) = edit(&a, "alex", second, "94", "misread again").await?;
    sqlx::query(
        "update profile_grant set role = 'caregiver', categories = array['read:labs'] \
         where profile_id = $1 and user_id = $2",
    )
    .bind(alex)
    .bind(a.fam.user("sam"))
    .execute(&a.rt.pool)
    .await?;
    let source = async |who: &str, src: &str| -> anyhow::Result<Value> {
        let r = get(&a, who, &format!("/sources/{src}")).await?;
        anyhow::ensure!(r.status == StatusCode::OK, "{} {}", r.status, r.json());
        Ok(r.json())
    };
    let location = source("alex", &printed_src).await?["location"].clone();
    assert_eq!(location["page"], json!(2));

    let r = post(
        &a,
        "alex",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    // Alex and Sam are Lucía's guardians
    for who in ["alex", "sam"] {
        let v = source(who, &src).await?;
        assert_eq!(v["status"], "retracted", "{who}: {v}");
        assert_eq!(v["printed"]["document"]["id"], json!(doc), "{who}: {v}");
        assert_eq!(v["printed"]["location"], location, "{who}: {v}");
        let reasons: Vec<&Value> = v["corrections"]
            .as_array()
            .map(|c| c.iter().map(|c| &c["reason"]).collect())
            .unwrap_or_default();
        assert_eq!(reasons, [&json!("misread"), &json!("misread again")], "{who}: {v}");
    }
    let page = get(&a, "alex", &format!("/documents/{doc}/pages/2.png")).await?;
    assert_eq!(page.status, StatusCode::OK, "{}", page.json());

    // Sam no longer reads Lucía's profile: the next read of the same source leaves the page out
    sqlx::query("delete from profile_grant where profile_id = $1 and user_id = $2")
        .bind(lucia)
        .bind(a.fam.user("sam"))
        .execute(&a.rt.pool)
        .await?;
    let v = source("sam", &src).await?;
    assert!(v.get("printed").is_none(), "{v}");
    assert!(!v.to_string().contains(&doc.to_string()), "{v}");
    let left = v["corrections"].as_array().cloned().unwrap_or_default();
    assert_eq!(left.len(), 1, "{v}");
    assert_eq!(
        (&left[0]["from"]["value"], &left[0]["to"]["value"]),
        (&json!("93"), &json!("94")),
        "{v}"
    );

    // on the profile the file is on now, a result read from it and corrected twice does the same
    let mut c = a.rt.pool.acquire().await?;
    let mut again: ownhealth_core::observations::ObservationIn = {
        let row = get_observation(&mut c, first).await?.expect("the printed row is kept");
        ownhealth_core::observations::ObservationIn::from_json(json!({
            "profile_id": lucia, "printed_name": row.printed_name, "printed_value": row.printed_value,
            "printed_unit": row.printed_unit, "value_num": "92", "loinc": row.loinc,
            "alias_group": row.alias_group, "unit_ucum": row.unit_ucum, "derivation_version": "test",
            "effective_at": "2026-09-14T08:00:00+00:00",
        }))?
    };
    again.document_id = Some(doc);
    let region = SrcIn {
        profile_id: Some(lucia),
        document_id: Some(doc),
        page_no: Some(2),
        bbox: Some([10.0, 20.0, 30.0, 40.0]),
        ..SrcIn::new("document_region")
    };
    let printed = commit_observation(&mut c, &again, &SrcRef::New(region), CommitOptions::new("import")).await?;
    drop(c);
    let (second, _) = edit(&a, "lucia", printed.id, "93", "misread").await?;
    let (_, src) = edit(&a, "lucia", second, "94", "misread again").await?;
    let v = source("alex", &src).await?;
    assert_eq!(v["printed"]["document"]["id"], json!(doc), "{v}");
    assert_eq!(v["printed"]["location"]["bbox"], json!([10.0, 20.0, 30.0, 40.0]), "{v}");
    assert_eq!(v["corrections"].as_array().map(Vec::len), Some(2), "{v}");
    Ok(())
}

async fn upload(a: &App, pdf: &[u8]) -> anyhow::Result<Value> {
    let sha = a.rt.blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, pdf)?;
    let mut tx = a.rt.pool.begin().await?;
    let out = dispatch_upload(
        &mut tx,
        &a.rt.blobs,
        a.fam.household_id,
        a.fam.profile("alex"),
        &[StoredFile {
            filename: "LabNorte_2026-09-14.pdf".into(),
            sha256: sha,
            size: pdf.len() as i64,
        }],
        None,
    )
    .await?;
    tx.commit().await?;
    let items = out["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), 1);
    Ok(items[0].clone())
}

async fn drain(a: &App) -> R {
    let ctx = JobContext {
        pool: a.rt.pool.clone(),
        settings: Arc::clone(&a.rt.settings),
        blobs: a.rt.blobs.clone(),
        worker_id: "test".into(),
    };
    let kinds = ["import.pdf".to_string()];
    for _ in 0..20 {
        if run_one(&ctx, "core", Some(&kinds)).await?.is_none() {
            return Ok(());
        }
    }
    anyhow::bail!("the import.pdf queue did not drain in 20 runs")
}

async fn state(a: &App, doc: Uuid) -> anyhow::Result<(String, i64)> {
    let status: String = sqlx::query_scalar("select status from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    let current: i64 = sqlx::query_scalar(
        "select count(*) from observation where document_id = $1 and status in ('current', 'provisional')",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    Ok((status, current))
}

/// Uploading a file again after its document was retracted brings the document and its values back.
#[tokio::test]
async fn reupload_after_retract_brings_the_document_back() -> R {
    let a = app().await?;
    let pdf = labnorte();
    let first = upload(&a, &pdf).await?;
    drain(&a).await?;
    let doc: Uuid = first["document_id"].as_str().unwrap_or("").parse()?;
    let (status, imported) = state(&a, doc).await?;
    assert!(status == "active" && imported > 0);

    let r = post(
        &a,
        "alex",
        &format!("/documents/{doc}/retract"),
        json!({"reason": "uploaded twice"}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    assert_eq!(
        r.json()["retracted_observations"].as_array().map_or(0, Vec::len) as i64,
        imported
    );
    assert_eq!(state(&a, doc).await?, ("retracted".to_string(), 0));

    let again = upload(&a, &pdf).await?;
    assert_eq!(again["document_id"], json!(doc.to_string()));
    assert!(
        again["job_id"].as_i64().is_some() && again["duplicate"] != true,
        "{again}"
    );
    drain(&a).await?;
    assert_eq!(state(&a, doc).await?, ("active".to_string(), imported));
    Ok(())
}

// ------------------------------------------- sensitive documents (test_document_sensitive.py) ----

const SLIP: &[u8] = b"%PDF-1.4\n% synthetic LabNorte slip\n%%EOF\n";

/// A one-page LabNorte slip for `who` holding one result with `sensitivity`.
async fn doc_with(a: &App, who: &str, sensitivity: &[&str]) -> anyhow::Result<Uuid> {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let pid = a.fam.profile(who);
    let bytes = [SLIP, format!("{sensitivity:?}").as_bytes()].concat();
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("labnorte.pdf"),
            pages: Some(1),
            doc_type: Some("lab_report"),
            ..NewDocument::upload(
                a.fam.household_id,
                Some(pid),
                &sha,
                "application/pdf",
                SLIP.len() as i64,
            )
        },
    )
    .await?
    .id;
    let obs = ObservationIn::from_json(json!({
        "profile_id": pid, "printed_name": "VIH Ac", "printed_value": "97", "printed_unit": "mg/dL",
        "printed_ref_range": "< 130", "value_num": "97", "ref_high": "130", "loinc": "13457-7",
        "alias_group": "ldl_c", "unit_ucum": "mg/dL", "value_canonical": "97", "unit_canonical": "mg/dL",
        "derivation_version": "test", "effective_at": "2026-09-14T08:00:00+00:00",
        "document_id": doc, "sensitivity": sensitivity,
    }))?;
    let mut src = SrcIn::new("manual");
    src.profile_id = Some(pid);
    src.actor_kind = "system".into();
    commit_observation(&mut tx, &obs, &SrcRef::New(src), CommitOptions::new("import")).await?;
    tx.commit().await?;
    Ok(doc)
}

async fn page_text(a: &App, doc: Uuid, text: &str) -> R {
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, text_content, fts) \
         values ($1, 1, 595, 842, true, $2, to_tsvector('simple', $2))",
    )
    .bind(doc)
    .bind(text)
    .execute(&a.rt.pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn caregiver_cannot_fetch_a_sensitive_document() -> R {
    let a = app().await?;
    // Alex is caregiver on Carmen: read:labs, no read:sensitive
    let sensitive = doc_with(&a, "carmen", &["sexual_health"]).await?;
    let plain = doc_with(&a, "carmen", &[]).await?;
    let mut c = a.rt.pool.acquire().await?;
    assert!(ownhealth_core::documents::document_is_sensitive(&mut c, sensitive).await?);
    assert!(!ownhealth_core::documents::document_is_sensitive(&mut c, plain).await?);
    let r = get(&a, "alex", &format!("/documents/{sensitive}/file")).await?;
    assert_eq!(
        (r.status, &r.json()["detail"]["code"]),
        (StatusCode::FORBIDDEN, &json!("insufficient_scope")),
        "{}",
        r.json()
    );
    let r = get(&a, "alex", &format!("/documents/{sensitive}/pages/1.png")).await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = get(&a, "alex", &format!("/documents/{plain}/file")).await?;
    assert_eq!(r.status, StatusCode::OK);
    Ok(())
}

/// Issue 620: the pending tests of a report show only to a reader who may open its file.
#[tokio::test]
async fn the_details_name_the_pending_tests_only_of_a_report_the_reader_may_open() -> R {
    let a = app().await?;
    // Alex is caregiver on Carmen: read:labs, no read:sensitive
    let sensitive = doc_with(&a, "carmen", &["sexual_health"]).await?;
    let plain = doc_with(&a, "carmen", &[]).await?;
    for doc in [sensitive, plain] {
        sqlx::query(
            "insert into expected_test (report_document_id, printed_name, alias_group, reason) \
             values ($1, 'Made-up assay', 'made_up_group', 'Pendiente')",
        )
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
    }
    let pending = json!([{
        "printed_name": {"trust": "untrusted_text", "origin": "pdf_text_layer", "text": "Made-up assay"},
        "alias_group": "made_up_group",
        "reason": {"trust": "untrusted_text", "origin": "pdf_text_layer", "text": "Pendiente"},
    }]);
    for opens in [false, true] {
        if opens {
            sqlx::query(
                "update profile_grant set categories = array_append(categories, 'read:sensitive') \
                 where user_id = $1 and profile_id = $2",
            )
            .bind(a.fam.user("alex"))
            .bind(a.fam.profile("carmen"))
            .execute(&a.rt.pool)
            .await?;
        }
        let file = get(&a, "alex", &format!("/documents/{sensitive}/file")).await?;
        assert_eq!(file.status == StatusCode::OK, opens, "the file route");
        let details = get(&a, "alex", &format!("/documents/{sensitive}")).await?;
        assert_eq!(details.status, StatusCode::OK);
        let shown = if opens { pending.clone() } else { json!([]) };
        assert_eq!(
            details.json()["expected_tests"],
            shown,
            "sensitive report, opens {opens}"
        );
        let details = get(&a, "alex", &format!("/documents/{plain}")).await?.json();
        assert_eq!(details["expected_tests"], pending, "plain report, opens {opens}");
        let list = get(&a, "alex", "/profiles/carmen/documents").await?.json();
        assert_eq!(list["items"].as_array().map(Vec::len), Some(2), "{list}");
        assert!(!list.to_string().contains("Made-up assay"), "{list}");
    }
    Ok(())
}

#[tokio::test]
async fn search_without_read_sensitive_neither_matches_nor_quotes_a_sensitive_page() -> R {
    let a = app().await?;
    let sensitive = doc_with(&a, "carmen", &["sexual_health"]).await?;
    let plain = doc_with(&a, "carmen", &[]).await?;
    for d in [sensitive, plain] {
        page_text(&a, d, "LabNorte serologia VIH resultado reactivo").await?;
    }
    // Alex, caregiver on Carmen, is given read:documents_text but not read:sensitive
    sqlx::query(
        "update profile_grant set categories = array_append(categories, 'read:documents_text') \
         where user_id = $1 and profile_id = $2",
    )
    .bind(a.fam.user("alex"))
    .bind(a.fam.profile("carmen"))
    .execute(&a.rt.pool)
    .await?;
    let items = get(&a, "alex", "/profiles/carmen/documents?q=serologia").await?.json()["items"].clone();
    assert_eq!(items.as_array().map(|i| i.len()), Some(1), "{items}");
    assert_eq!(items[0]["id"], json!(plain.to_string()));
    let snippet = items[0]["snippet"]["text"].as_str().unwrap_or_default().to_lowercase();
    assert!(snippet.contains("serologia"), "{items}");
    // the filename still matches every document, without a snippet from the sensitive one
    let items = get(&a, "alex", "/profiles/carmen/documents?q=labnorte").await?.json()["items"].clone();
    let by_id: std::collections::HashMap<String, Value> = items
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| (i["id"].as_str().unwrap_or_default().to_string(), i.clone()))
        .collect();
    let ids: std::collections::BTreeSet<&String> = by_id.keys().collect();
    assert_eq!(ids, [&sensitive.to_string(), &plain.to_string()].into_iter().collect());
    assert_eq!(by_id[&sensitive.to_string()]["snippet"], Value::Null);
    // the owner of the data (Alex on his own profile has read:sensitive) is unaffected
    let mine = doc_with(&a, "alex", &["sexual_health"]).await?;
    page_text(&a, mine, "LabNorte serologia VIH").await?;
    let items = get(&a, "alex", "/profiles/alex/documents?q=serologia").await?.json()["items"].clone();
    assert_eq!(items.as_array().map(|i| i.len()), Some(1), "{items}");
    assert_eq!(items[0]["id"], json!(mine.to_string()));
    assert_ne!(items[0]["snippet"], Value::Null);
    Ok(())
}

/// A document whose stored file is gone answers 404, not "the server failed", and names no hash.
#[tokio::test]
async fn a_document_whose_file_is_gone_answers_404() -> R {
    let a = app().await?;
    let doc = doc_with(&a, "alex", &[]).await?;
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert!(a.rt.blobs.delete(ownhealth_core::blobs::BlobOwner::Reference, &sha)?);
    let r = get(&a, "alex", &format!("/documents/{doc}/file")).await?;
    let body = String::from_utf8_lossy(&r.bytes).into_owned();
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(r.json()["detail"]["code"], "blob_missing", "{body}");
    assert!(!body.contains(&sha[..12]), "{body}");
    Ok(())
}

/// A sealed file that no longer opens (a changed byte in its first record, or its last) answers
/// 500 before any byte goes out, never a 200 that stops part way, and the body names no hash and no
/// path.
#[tokio::test]
async fn a_sealed_file_that_does_not_open_answers_500_before_any_byte() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    let ok = get(&a, "alex", &format!("/documents/{doc}/file")).await?;
    assert_eq!(ok.status, StatusCode::OK);
    let mut files = Vec::new();
    let mut todo = vec![a._dir.path().join("blobs").join("enc")];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d)? {
            let p = e?.path();
            if p.is_dir() {
                todo.push(p);
            } else {
                files.push(p);
            }
        }
    }
    // the document's file and its page images: change each the same way
    assert!(!files.is_empty());
    let good: Vec<Vec<u8>> = files.iter().map(std::fs::read).collect::<Result<_, _>>()?;
    let put = |change: &dyn Fn(&mut Vec<u8>)| -> R {
        for (f, g) in files.iter().zip(&good) {
            let mut bytes = g.clone();
            change(&mut bytes);
            std::fs::set_permissions(f, std::os::unix::fs::PermissionsExt::from_mode(0o640))?;
            std::fs::write(f, &bytes)?;
        }
        Ok(())
    };
    let first_record = |b: &mut Vec<u8>| b[ownhealth_core::keys::HEADER + 3] ^= 1;
    let last_tag = |b: &mut Vec<u8>| {
        let at = b.len() - 2;
        b[at] ^= 1;
    };
    for (what, change) in [
        ("first record", &first_record as &dyn Fn(&mut Vec<u8>)),
        ("last tag", &last_tag),
    ] {
        put(change)?;
        let r = get(&a, "alex", &format!("/documents/{doc}/file")).await?;
        let body = String::from_utf8_lossy(&r.bytes).into_owned();
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{what}: {body}");
        assert_eq!(r.json()["detail"]["code"], "internal", "{body}");
        assert!(!body.contains(&sha[..12]) && !body.contains("blobs"), "{body}");
    }
    put(&|_| {})?;
    assert_eq!(
        get(&a, "alex", &format!("/documents/{doc}/file")).await?.bytes,
        ok.bytes
    );
    Ok(())
}

#[tokio::test]
async fn document_bytes_are_never_kept_in_the_browser_cache() -> R {
    let a = app().await?;
    let doc = doc_with(&a, "alex", &[]).await?;
    let r = get(&a, "alex", &format!("/documents/{doc}/file")).await?;
    assert_eq!(r.status, StatusCode::OK);
    let cache = r
        .headers
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(cache.contains("no-store"), "{cache}");
    // the bytes stream from the blob with their length up front
    let len = r
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert_eq!(len, r.bytes.len().to_string());
    assert!(r.bytes.starts_with(SLIP));
    Ok(())
}

/// The document list and detail carry flags that depend on who reads them (a card's rows, import
/// counts), so no browser or proxy keeps them either.
#[tokio::test]
async fn document_json_is_never_kept_in_a_cache() -> R {
    let a = app().await?;
    let doc = doc_with(&a, "alex", &[]).await?;
    for uri in [format!("/documents/{doc}"), "/profiles/alex/documents".to_string()] {
        let r = get(&a, "alex", &uri).await?;
        assert_eq!(r.status, StatusCode::OK, "{uri}");
        let cache = r
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert_eq!(cache, "private, no-store", "{uri}");
    }
    Ok(())
}

/// How many of `p`'s sealed files the store holds.
fn sealed_of(a: &App, p: Uuid) -> anyhow::Result<usize> {
    let prefix = format!("{}/", p.simple());
    let files = ownhealth_core::blobs::tree_files(&a.rt.settings.blobs_path())?;
    Ok(files.keys().filter(|k| k.starts_with(&prefix)).count())
}

/// Run the queued removals of moved documents' old copies.
async fn drop_moved(a: &App) -> anyhow::Result<usize> {
    ownhealth_auth::register();
    let kinds = ["blobs.drop_moved".to_string()];
    Ok(ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 10, Some(&kinds)).await?)
}

/// The move commits with a queued job that removes the old profile's copies, so a crash or an
/// error right after the commit leaves them to a retry, never under the old key for good.
#[tokio::test]
async fn a_move_queues_the_removal_of_the_old_copies_with_its_commit() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let (alex, lucia) = (a.fam.profile("alex"), a.fam.profile("lucia"));
    let before = sealed_of(&a, alex)?;
    let r = post(
        &a,
        "alex",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    let queued: Vec<Value> =
        sqlx::query_scalar("select payload from job where kind = 'blobs.drop_moved' and state = 'queued'")
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(queued.len(), 1, "no retry of the old copies' removal was queued");
    assert_eq!(queued[0]["profile_id"], json!(alex));
    assert_eq!(drop_moved(&a).await?, 1);
    assert_eq!((sealed_of(&a, alex)?, sealed_of(&a, lucia)?), (0, before));
    Ok(())
}

/// Two moves of one document at once: the second reads the owner the first left, under the row
/// lock, so it copies from that profile and removes that profile's copies, not the stale owner's.
#[tokio::test]
async fn a_move_reads_the_owner_under_the_document_lock() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let (alex, lucia) = (a.fam.profile("alex"), a.fam.profile("lucia"));
    let before = sealed_of(&a, alex)?;
    // the first move holds the document row while the second request arrives
    let mut first = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut first, &a.rt.blobs, doc, lucia, a.fam.user("alex"), None)
        .await?;
    let path = format!("/documents/{doc}/assign");
    let (second, committed) = tokio::join!(post(&a, "alex", &path, json!({"profile": "alex"})), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        first.commit().await
    });
    committed?;
    let second = second?;
    assert_eq!(second.status, StatusCode::OK, "{}", second.json());
    drop_moved(&a).await?;
    assert_eq!(
        sealed_of(&a, lucia)?,
        0,
        "Lucía keeps copies of a document she no longer holds"
    );
    assert_eq!(sealed_of(&a, alex)?, before);
    let f = get(&a, "alex", &format!("/documents/{doc}/file")).await?;
    assert_eq!(f.status, StatusCode::OK);
    Ok(())
}

/// The profile of document `doc` now.
async fn owner_of(a: &App, doc: Uuid) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?)
}

/// Alex's LabNorte report on Lucía's profile, where Alex and Sam are both guardians and may move it.
async fn on_lucia(a: &App) -> anyhow::Result<Uuid> {
    let doc = imported(a).await?;
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(
        &mut tx,
        &a.rt.blobs,
        doc,
        a.fam.profile("lucia"),
        a.fam.user("alex"),
        None,
    )
    .await?;
    tx.commit().await?;
    drop_moved(a).await?;
    Ok(doc)
}

/// Two moves of one document at once, by two people: Alex moves it from Lucía to himself while Sam
/// asks to move it from Lucía to Sam. Sam may move Lucía's documents, not Alex's. Sam's permission
/// check reads the owner under the row lock, so it sees the profile Alex's move left and refuses: the
/// document stays with Alex, and Sam's key never gets a copy.
#[tokio::test]
async fn a_second_move_is_checked_against_the_owner_the_first_move_left() -> R {
    let a = app().await?;
    let doc = on_lucia(&a).await?;
    let (alex, sam) = (a.fam.profile("alex"), a.fam.profile("sam"));
    // Alex's move holds the document row while Sam's request arrives
    let mut first = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut first, &a.rt.blobs, doc, alex, a.fam.user("alex"), None)
        .await?;
    let path = format!("/documents/{doc}/assign");
    let (second, committed) = tokio::join!(post(&a, "sam", &path, json!({"profile": "sam"})), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        first.commit().await
    });
    committed?;
    let second = second?;
    assert!(
        matches!(second.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "Sam moved a document of Alex's: {} {}",
        second.status,
        second.json()
    );
    assert_eq!(owner_of(&a, doc).await?, Some(alex));
    drop_moved(&a).await?;
    assert_eq!(sealed_of(&a, sam)?, 0, "Sam's key got a copy of Alex's document");
    Ok(())
}

/// The same race through the review queue: Sam accepts a document_identity item of Lucía's document
/// (suggesting Sam) while Alex's move of that document to himself is in flight. The accept waits for
/// the move, then refuses: the move closed the item, and the document is Alex's now.
#[tokio::test]
async fn an_accept_racing_a_move_is_checked_against_the_owner_the_move_left() -> R {
    let a = app().await?;
    let doc = on_lucia(&a).await?;
    let (alex, lucia, sam) = (a.fam.profile("alex"), a.fam.profile("lucia"), a.fam.profile("sam"));
    let mut c = a.rt.pool.acquire().await?;
    let item = ownhealth_core::review::create_item(
        &mut c,
        &ownhealth_core::review::ReviewItemIn {
            kind: "document_identity".into(),
            household_id: Some(a.fam.household_id),
            profile_id: Some(lucia),
            document_id: Some(doc),
            payload: json!({"suggested_profile_id": sam.to_string()}),
            reasons: vec!["name_mismatch".into()],
            ..Default::default()
        },
    )
    .await?;
    drop(c);
    // Alex's move holds the document row while Sam's request arrives
    let mut first = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut first, &a.rt.blobs, doc, alex, a.fam.user("alex"), None)
        .await?;
    let path = format!("/review/{item}/accept");
    let (second, committed) = tokio::join!(post(&a, "sam", &path, json!({})), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        first.commit().await
    });
    committed?;
    let second = second?;
    assert!(
        matches!(
            second.status,
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::CONFLICT
        ),
        "unexpected response to Sam's accept: {} {}",
        second.status,
        second.json()
    );
    assert_eq!(owner_of(&a, doc).await?, Some(alex));
    drop_moved(&a).await?;
    assert_eq!(sealed_of(&a, sam)?, 0, "Sam's key got a copy of Alex's document");
    Ok(())
}

/// A document with no profile yet is sealed under a key of its own (its item key), never in the plain
/// layout. Assigning it seals its files again under the profile's key in the move's transaction,
/// shreds the item key there, and the queued removal takes the item's folder.
#[tokio::test]
async fn a_document_with_no_profile_is_sealed_under_its_own_key_and_re_keyed_on_assignment() -> R {
    use ownhealth_core::blobs::{BlobError, BlobOwner, BlobStore, tree_files};
    let a = app().await?;
    let pdf = labnorte();
    let scratch = tempfile::tempdir()?;
    let sha = BlobStore::new(scratch.path())?.put_bytes(BlobOwner::Reference, &pdf)?;
    let mut c = a.rt.pool.acquire().await?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("unassigned.pdf"),
            pages: Some(3),
            ..NewDocument::upload(a.fam.household_id, None, &sha, "application/pdf", pdf.len() as i64)
        },
    )
    .await?
    .id;
    drop(c);
    assert_eq!(a.rt.blobs.put_bytes(BlobOwner::Pending(doc), &pdf)?, sha);
    let keys: Vec<String> = tree_files(&a.rt.settings.blobs_path())?.into_keys().collect();
    let item_prefix = format!("pending/{}/", doc.simple());
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert!(
        keys[0].starts_with(&item_prefix),
        "not under the item's own key: {keys:?}"
    );
    assert_eq!(a.rt.blobs.get_bytes(BlobOwner::Pending(doc), &sha)?, pdf);
    for other in [BlobOwner::Pending(Uuid::new_v4()), BlobOwner::Reference] {
        assert!(
            matches!(a.rt.blobs.get_bytes(other, &sha), Err(BlobError::NotFound)),
            "{other:?}"
        );
    }
    let live = "select count(*) from pending_key where item_id = $1 and wrapped_dek is not null";
    let count = |sql: &'static str| {
        let pool = a.rt.pool.clone();
        async move { sqlx::query_scalar::<_, i64>(sql).bind(doc).fetch_one(&pool).await }
    };
    assert_eq!(count(live).await?, 1);
    let alex = a.fam.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &a.rt.blobs, doc, alex, a.fam.user("alex"), None).await?;
    tx.commit().await?;
    assert_eq!(count(live).await?, 0, "the item key outlived the assignment");
    let queued: Vec<Value> =
        sqlx::query_scalar("select payload from job where kind = 'blobs.drop_moved' and state = 'queued'")
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["pending_id"], json!(doc));
    assert_eq!(drop_moved(&a).await?, 1);
    let keys: Vec<String> = tree_files(&a.rt.settings.blobs_path())?.into_keys().collect();
    assert!(
        !keys.iter().any(|k| k.starts_with("pending/")),
        "the item's folder stayed: {keys:?}"
    );
    assert_eq!(sealed_of(&a, alex)?, 1);
    assert!(matches!(
        a.rt.blobs.get_bytes(BlobOwner::Pending(doc), &sha),
        Err(BlobError::NotFound)
    ));
    let f = get(&a, "alex", &format!("/documents/{doc}/file")).await?;
    assert_eq!(f.status, StatusCode::OK);
    assert!(f.bytes == pdf, "Alex reads other bytes than the document");
    Ok(())
}

/// Accepting a document_identity item moves the document like the assign route does: the new
/// profile opens its files, and the old profile's copies go.
#[tokio::test]
async fn accepting_a_document_identity_moves_the_files_to_the_new_key() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let (alex, lucia) = (a.fam.profile("alex"), a.fam.profile("lucia"));
    let before = sealed_of(&a, alex)?;
    let mut c = a.rt.pool.acquire().await?;
    let item = ownhealth_core::review::create_item(
        &mut c,
        &ownhealth_core::review::ReviewItemIn {
            kind: "document_identity".into(),
            household_id: Some(a.fam.household_id),
            profile_id: Some(alex),
            document_id: Some(doc),
            payload: json!({"suggested_profile_id": lucia.to_string()}),
            reasons: vec!["name_mismatch".into()],
            ..Default::default()
        },
    )
    .await?;
    drop(c);
    let r = post(&a, "alex", &format!("/review/{item}/accept"), json!({})).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    drop_moved(&a).await?;
    assert_eq!((sealed_of(&a, alex)?, sealed_of(&a, lucia)?), (0, before));
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert!(
        !a.rt
            .blobs
            .get_bytes(ownhealth_core::blobs::BlobOwner::Profile(lucia), &sha)?
            .is_empty()
    );
    Ok(())
}

/// The old profile's copy is removed only once no document of that profile names the same bytes,
/// checked under a lock an upload of those bytes takes too: an upload still in flight keeps it.
#[tokio::test]
async fn removing_an_old_copy_waits_for_an_upload_of_the_same_bytes() -> R {
    let a = app().await?;
    let lucia = a.fam.profile("lucia");
    let bytes = b"%PDF-1.7 synthetic LabNorte report Lucia uploads again".to_vec();
    let owner = ownhealth_core::blobs::BlobOwner::Profile(lucia);
    // her copy from a document that moved to someone else
    let sha = a.rt.blobs.put_bytes(owner, &bytes)?;
    // her new upload of the same bytes: the row is written, not committed yet
    let mut up = a.rt.pool.begin().await?;
    create_document(
        &mut up,
        &NewDocument::upload(
            a.fam.household_id,
            Some(lucia),
            &sha,
            "application/pdf",
            bytes.len() as i64,
        ),
    )
    .await?;
    let mut c = a.rt.pool.acquire().await?;
    let moved = ownhealth_core::documents::Moved {
        from: owner,
        shas: vec![sha.clone()],
    };
    let (dropped, committed) = tokio::join!(
        ownhealth_auth::household::drop_moved_copies(&mut c, &a.rt.blobs, moved),
        async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            up.commit().await
        }
    );
    committed?;
    assert_eq!(
        dropped.map_err(|e| anyhow::anyhow!("{e}"))?,
        ownhealth_auth::household::Dropped::Gone(0)
    );
    assert_eq!(a.rt.blobs.get_bytes(owner, &sha)?, bytes, "the upload lost its file");
    Ok(())
}

/// A move back to the profile a document just left reuses that profile's copies. The removal the
/// first move queued for them runs while the move back is still open: it waits for the move back to
/// commit, then sees the document on that profile again and keeps the copies.
#[tokio::test]
async fn a_move_back_keeps_the_copies_the_first_move_queued_for_removal() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let (alex, lucia) = (a.fam.profile("alex"), a.fam.profile("lucia"));
    let before = sealed_of(&a, alex)?;
    let r = post(
        &a,
        "alex",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    // the move back finds Alex's copies still there, and has not committed when the removal runs
    let mut back = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut back, &a.rt.blobs, doc, alex, a.fam.user("alex"), None)
        .await?;
    let (dropped, committed) = tokio::join!(drop_moved(&a), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        back.commit().await
    });
    committed?;
    dropped?;
    drop_moved(&a).await?;
    assert_eq!(
        (sealed_of(&a, alex)?, sealed_of(&a, lucia)?),
        (before, 0),
        "the move back lost the copies it reused"
    );
    let f = get(&a, "alex", &format!("/documents/{doc}/file")).await?;
    assert_eq!(f.status, StatusCode::OK);
    Ok(())
}

/// A document with no profile moves to Alex, and the removal of its item folder is still queued when a
/// move takes it back to no profile. Its item key was shredded with the first move, so the move back has
/// nowhere safe to keep its files: it is refused before it copies anything, and once the queued removals
/// run, the document still opens for the owner it has.
#[tokio::test]
async fn a_move_back_to_no_profile_before_the_item_folder_goes_loses_no_file() -> R {
    use ownhealth_core::blobs::{BlobOwner, BlobStore};
    let a = app().await?;
    let pdf = labnorte();
    let scratch = tempfile::tempdir()?;
    let sha = BlobStore::new(scratch.path())?.put_bytes(BlobOwner::Reference, &pdf)?;
    let mut c = a.rt.pool.acquire().await?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("unassigned.pdf"),
            pages: Some(3),
            ..NewDocument::upload(a.fam.household_id, None, &sha, "application/pdf", pdf.len() as i64)
        },
    )
    .await?
    .id;
    drop(c);
    assert_eq!(a.rt.blobs.put_bytes(BlobOwner::Pending(doc), &pdf)?, sha);
    let alex = a.fam.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &a.rt.blobs, doc, alex, a.fam.user("alex"), None).await?;
    tx.commit().await?;
    // back to no profile, as a move would run it, while the item folder's removal waits
    let mut tx = a.rt.pool.begin().await?;
    let locked = ownhealth_core::review_locks::lock_document_for_change(&mut tx, doc, None).await?;
    let from: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(from, Some(alex));
    sqlx::query("update document set profile_id = null where id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    let back = ownhealth_core::documents::rekey_document(&mut tx, &a.rt.blobs, &locked, doc, from, None).await;
    if back.is_ok() {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    drop_moved(&a).await?;
    drop_moved(&a).await?;
    let owner = owner_of(&a, doc).await?;
    let kept = a.rt.blobs.get_bytes(BlobOwner::of_document(owner, doc), &sha);
    assert!(
        kept.as_ref().is_ok_and(|bytes| *bytes == pdf),
        "the document on {owner:?} lost its file ({:?}); the move back answered {back:?}",
        kept.err()
    );
    let refused = back.err().map(|e| e.to_string()).unwrap_or_default();
    assert!(
        refused.contains("no profile"),
        "the move back was not refused for its reason: {refused:?}"
    );
    Ok(())
}

/// A document with no profile that waits more than a day keeps its key and its file through the
/// sweep: only an item that no longer waits loses its key after a day.
#[tokio::test]
async fn a_document_with_no_profile_waiting_two_days_keeps_its_key_through_the_sweep() -> R {
    use ownhealth_core::blobs::{BlobOwner, BlobStore};
    let a = app().await?;
    let pdf = labnorte();
    let scratch = tempfile::tempdir()?;
    let sha = BlobStore::new(scratch.path())?.put_bytes(BlobOwner::Reference, &pdf)?;
    let mut c = a.rt.pool.acquire().await?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("unassigned.pdf"),
            pages: Some(3),
            ..NewDocument::upload(a.fam.household_id, None, &sha, "application/pdf", pdf.len() as i64)
        },
    )
    .await?
    .id;
    assert_eq!(a.rt.blobs.put_bytes(BlobOwner::Pending(doc), &pdf)?, sha);
    sqlx::query("update pending_key set created_at = now() - interval '2 days' where item_id = $1")
        .bind(doc)
        .execute(&mut *c)
        .await?;
    assert_eq!(
        a.rt.blobs.sweep_unkeyed(&mut c).await?,
        0,
        "the sweep removed a waiting document"
    );
    let live: i64 =
        sqlx::query_scalar("select count(*) from pending_key where item_id = $1 and wrapped_dek is not null")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(live, 1, "the sweep shredded the key of a document still waiting");
    let fresh = BlobStore::for_settings(&a.rt.settings)?;
    assert!(fresh.get_bytes(BlobOwner::Pending(doc), &sha)? == pdf);
    Ok(())
}

#[tokio::test]
async fn reviewed_metadata_correction_checks_visibility_before_revision_and_lifecycle() -> R {
    use ownhealth_core::access::Principal;
    use ownhealth_core::documents::{MetadataPatch, correct_metadata};

    let a = app().await?;
    let doc = imported(&a).await?;
    let alex = a.fam.profile("alex");
    let actor = |name| Principal::session(a.fam.user(name), a.fam.household_id);
    let revision: Uuid = sqlx::query_scalar("select revision from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    sqlx::query(
        "update profile_grant set role = 'caregiver', categories = array['read:labs']
         where user_id = $1 and profile_id = $2",
    )
    .bind(a.fam.user("sam"))
    .bind(alex)
    .execute(&a.rt.pool)
    .await?;
    sqlx::query("update document set flags = flags || '{\"sensitive\": 1}' where id = $1")
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
    let report_date = chrono::NaiveDate::from_ymd_opt(2026, 9, 14).expect("valid synthetic report date");
    let patch = MetadataPatch {
        title: Some(Some("Corrected title".into())),
        report_date: Some(Some(report_date)),
    };
    let mut tx = a.rt.pool.begin().await?;
    let hidden = correct_metadata(
        &mut tx,
        &actor("sam"),
        alex,
        doc,
        Uuid::nil(),
        &patch,
        "Synthetic correction",
    )
    .await
    .expect_err("a hidden or missing document cannot be corrected");
    let missing = correct_metadata(
        &mut tx,
        &actor("sam"),
        alex,
        Uuid::nil(),
        Uuid::nil(),
        &patch,
        "Synthetic correction",
    )
    .await
    .expect_err("a hidden or missing document cannot be corrected");
    assert!(matches!(hidden, ownhealth_core::Error::NotFound(_)));
    assert_eq!(hidden.to_string(), missing.to_string());

    let metadata = correct_metadata(
        &mut tx,
        &actor("alex"),
        alex,
        doc,
        revision,
        &patch,
        "Synthetic correction",
    )
    .await?;
    assert_ne!(metadata.revision, revision);
    assert_eq!(metadata.title.as_deref(), Some("Corrected title"));
    assert_eq!(metadata.report_date, Some(report_date));
    let stale = correct_metadata(
        &mut tx,
        &actor("alex"),
        alex,
        doc,
        revision,
        &patch,
        "Synthetic correction",
    )
    .await;
    assert!(matches!(stale, Err(ownhealth_core::Error::Lifecycle(_))));
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn reviewed_lifecycle_move_requires_import_on_the_destination() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let alex = a.fam.profile("alex");
    let lucia = a.fam.profile("lucia");
    sqlx::query("update profile_grant set role = 'viewer' where user_id = $1 and profile_id = $2")
        .bind(a.fam.user("alex"))
        .bind(lucia)
        .execute(&a.rt.pool)
        .await?;
    let path = format!("/documents/{doc}/assign");
    let denied = post(&a, "alex", &path, json!({"profile": "lucia"})).await?;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.json());
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, alex);
    Ok(())
}

#[tokio::test]
async fn assign_locks_profile_before_document_and_never_deadlocks_with_import() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let alex = a.fam.profile("alex");
    let lucia = a.fam.profile("lucia");

    // Hold Alex's profile FOR NO KEY UPDATE, as blob-backed Apple Health / C-CDA imports do
    // before reactivating or locking the document row.
    let mut import_tx = a.rt.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for no key update")
        .bind(alex)
        .execute(&mut *import_tx)
        .await?;

    let path = format!("/documents/{doc}/assign");
    let assign_fut = post(&a, "alex", &path, json!({"profile": "lucia"}));
    let import_fut = async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_locks l join pg_stat_activity act on act.pid = l.pid \
                 where not l.granted and act.datname = current_database()",
            )
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting > 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "assign never blocked on the held profile lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        // Locking the document row now must not deadlock (40P01) against assign.
        sqlx::query("select 1 from document where id = $1 for update")
            .bind(doc)
            .execute(&mut *import_tx)
            .await?;
        import_tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };

    let (resp, import_res) = tokio::join!(assign_fut, import_fut);
    import_res?;
    let resp = resp?;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.json());
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, lucia);
    Ok(())
}

#[tokio::test]
async fn assign_opposite_direction_cgm_moves_never_deadlock_on_advisory_export_locks() -> R {
    let a = app().await?;
    let alex = a.fam.profile("alex");
    let lucia = a.fam.profile("lucia");
    let mut tx = a.rt.pool.begin().await?;
    let sha_a =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), b"cgm-a-bytes")?;
    let doc_a = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm_a.csv"),
            channel: "upload",
            doc_type: Some("wearables"),
            ..NewDocument::upload(a.fam.household_id, Some(alex), &sha_a, "text/csv", 11)
        },
    )
    .await?
    .id;
    // each document in a transaction of its own: one that claims Alex's file locks no other profile
    tx.commit().await?;
    let mut tx = a.rt.pool.begin().await?;
    let sha_b =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(lucia), b"cgm-b-bytes")?;
    let doc_b = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm_b.csv"),
            channel: "upload",
            doc_type: Some("wearables"),
            ..NewDocument::upload(a.fam.household_id, Some(lucia), &sha_b, "text/csv", 11)
        },
    )
    .await?
    .id;
    sqlx::query("update document set flags = flags || '{\"cgm_csv\": {}}'::jsonb where id in ($1, $2)")
        .bind(doc_a)
        .bind(doc_b)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    // Two concurrent moves hold Alex's and Lucía's CGM export locks while swapping doc_a and doc_b.
    let mut move_a = a.rt.pool.begin().await?;
    ownhealth_core::documents::lock_exports(&mut move_a, alex, "cgm_csv").await?;
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(lucia)
        .bind(doc_a)
        .execute(&mut *move_a)
        .await?;

    let mut move_b = a.rt.pool.begin().await?;
    ownhealth_core::documents::lock_exports(&mut move_b, lucia, "cgm_csv").await?;
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(alex)
        .bind(doc_b)
        .execute(&mut *move_b)
        .await?;

    let path_a = format!("/documents/{doc_a}/assign");
    let path_b = format!("/documents/{doc_b}/assign");
    let assign_a = post(&a, "alex", &path_a, json!({"profile": "lucia"}));
    let assign_b = post(&a, "alex", &path_b, json!({"profile": "alex"}));
    let release = async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_locks l join pg_stat_activity act on act.pid = l.pid \
                 where not l.granted and l.locktype = 'advisory' and act.datname = current_database()",
            )
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting >= 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "both assigns must wait on their old owners' CGM advisory locks (saw {waiting})"
            );
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        // Commit both opposite-direction moves so each waiting assign wakes up with a stale owner.
        move_a.commit().await?;
        move_b.commit().await?;
        Ok::<_, anyhow::Error>(())
    };

    let (res_a, res_b, rel) = tokio::join!(assign_a, assign_b, release);
    rel?;
    let res_a = res_a?;
    let res_b = res_b?;
    assert_eq!(res_a.status, StatusCode::OK, "assign_a failed: {}", res_a.json());
    assert_eq!(res_b.status, StatusCode::OK, "assign_b failed: {}", res_b.json());
    Ok(())
}

#[tokio::test]
async fn assign_rechecks_document_scope_after_concurrent_classification_as_lab_report() -> R {
    let a = app().await?;
    let alex = a.fam.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), b"untyped-pdf-bytes")?;
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("incoming.pdf"),
            channel: "upload",
            doc_type: None,
            ..NewDocument::upload(a.fam.household_id, Some(alex), &sha, "application/pdf", 17)
        },
    )
    .await?
    .id;
    let lucia = a.fam.profile("lucia");
    // Give Sam caregiver import access on Alex with read:records ONLY (no read:labs), and caregiver on Lucía.
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories) \
         values ($1, $2, 'caregiver', array['read:records']) \
         on conflict (profile_id, user_id) do update set role = 'caregiver', categories = array['read:records']",
    )
    .bind(alex)
    .bind(a.fam.user("sam"))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories) \
         values ($1, $2, 'caregiver', array['read:records', 'read:labs']) \
         on conflict (profile_id, user_id) do update set role = 'caregiver', categories = array['read:records', 'read:labs']",
    )
    .bind(lucia)
    .bind(a.fam.user("sam"))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // Hold Alex's profile FOR NO KEY UPDATE as PDF import does while classifying the document.
    let mut classify_tx = a.rt.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for no key update")
        .bind(alex)
        .execute(&mut *classify_tx)
        .await?;

    let path = format!("/documents/{doc}/assign");
    let assign_fut = post(&a, "sam", &path, json!({"profile": "lucia"}));
    let classify_fut = async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_locks l join pg_stat_activity act on act.pid = l.pid \
                 where not l.granted and act.datname = current_database()",
            )
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting > 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "assign never blocked on Alex's profile lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        sqlx::query("update document set doc_type = 'lab_report' where id = $1")
            .bind(doc)
            .execute(&mut *classify_tx)
            .await?;
        classify_tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };

    let (resp, classify_res) = tokio::join!(assign_fut, classify_fut);
    classify_res?;
    let resp = resp?;
    assert_eq!(
        resp.status,
        StatusCode::FORBIDDEN,
        "caregiver without read:labs must not move a newly classified lab_report: {}",
        resp.json()
    );
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, alex, "document must remain on Alex after denied assign");
    Ok(())
}

/// The mirror of the test above: a caregiver with `read:labs` but not `read:records` may move a PDF
/// that an import running at the same time classifies as a lab report. The scope check waits for
/// the locked row instead of refusing the untyped PDF it read before the import committed.
#[tokio::test]
async fn assign_checks_document_scope_on_the_classification_the_import_commits() -> R {
    let a = app().await?;
    let alex = a.fam.profile("alex");
    let lucia = a.fam.profile("lucia");
    let mut tx = a.rt.pool.begin().await?;
    let sha = a.rt.blobs.put_bytes(
        ownhealth_core::blobs::BlobOwner::Profile(alex),
        b"untyped-lab-pdf-bytes",
    )?;
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("incoming-lab.pdf"),
            channel: "upload",
            doc_type: None,
            ..NewDocument::upload(a.fam.household_id, Some(alex), &sha, "application/pdf", 21)
        },
    )
    .await?
    .id;
    for profile in [alex, lucia] {
        sqlx::query(
            "insert into profile_grant (profile_id, user_id, role, categories) \
             values ($1, $2, 'caregiver', array['read:labs']) \
             on conflict (profile_id, user_id) do update set role = 'caregiver', categories = array['read:labs']",
        )
        .bind(profile)
        .bind(a.fam.user("sam"))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let mut classify_tx = a.rt.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for no key update")
        .bind(alex)
        .execute(&mut *classify_tx)
        .await?;

    let path = format!("/documents/{doc}/assign");
    let assign_fut = post(&a, "sam", &path, json!({"profile": "lucia"}));
    let classify_fut = async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_locks l join pg_stat_activity act on act.pid = l.pid \
                 where not l.granted and act.datname = current_database()",
            )
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting > 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                // The move answered without waiting; let the assertions below say how.
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        sqlx::query("update document set doc_type = 'lab_report' where id = $1")
            .bind(doc)
            .execute(&mut *classify_tx)
            .await?;
        classify_tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };

    let (resp, classify_res) = tokio::join!(assign_fut, classify_fut);
    classify_res?;
    let resp = resp?;
    assert_eq!(
        resp.status,
        StatusCode::OK,
        "a caregiver with read:labs may move the lab report the import classified: {}",
        resp.json()
    );
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, lucia);
    Ok(())
}

/// A SMART Health Card stored for Alex, in the form a pasted card takes (`text/plain`).
async fn smart_health_card(a: &App) -> anyhow::Result<Uuid> {
    let alex = a.fam.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    let sha = a.rt.blobs.put_bytes(
        ownhealth_core::blobs::BlobOwner::Profile(alex),
        b"shc:/5676290952432060",
    )?;
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("SMART Health Card"),
            channel: "shc",
            ..NewDocument::upload(a.fam.household_id, Some(alex), &sha, "text/plain", 21)
        },
    )
    .await?
    .id;
    sqlx::query("update document set flags = flags || '{\"shc\": [], \"fhir_issuer\": \"https://labnorte.example\"}'::jsonb where id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(doc)
}

/// No job reads a card's bundle again (a move re-imports it as a PDF), so a card that added a
/// relative stays where it is instead of losing the relative on the way.
#[tokio::test]
async fn a_card_that_added_a_relative_cannot_move_and_keeps_the_relative() -> R {
    use ownhealth_core::family::{self, MemberIn};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let alex = a.fam.profile("alex");
    let doc = smart_health_card(&a).await?;
    let mut tx = a.rt.pool.begin().await?;
    let mut mother = MemberIn::new(alex, "MTH");
    mother.display_name = Some("Card relative".into());
    let src = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        document_id: Some(doc),
        import_ref: Some("shc-test/FamilyMemberHistory/mother".into()),
        ..SrcIn::new("fhir_import")
    });
    let member = family::add(&mut tx, &mother, &src, "person", None, None).await?.id;
    tx.commit().await?;

    let resp = post(
        &a,
        "alex",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(resp.status, StatusCode::CONFLICT, "{}", resp.json());
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, alex, "the card stays on Alex");
    let status: String = sqlx::query_scalar("select status from family_member where id = $1")
        .bind(member)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(status, "current", "the relative the card added is kept");
    Ok(())
}

/// Only the card's own local relatives hold it in place. A manual correction that cites the card
/// belongs to the shared relative, so the card moves and the shared relative keeps its link and its
/// revisions exactly as they were.
#[tokio::test]
async fn a_card_cited_by_a_shared_correction_moves_without_touching_the_shared_relative() -> R {
    use ownhealth_core::family::{self, MemberIn};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let alex = a.fam.profile("alex");
    let user = a.fam.user("alex");
    let doc = smart_health_card(&a).await?;
    let mut conn = a.rt.pool.acquire().await?;
    let mut relative = MemberIn::new(alex, "GGRFTH");
    relative.deceased = true;
    let manual = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(user))
    });
    let link = family::ancestors::create(&mut conn, &relative, &manual, "person", Some(user))
        .await?
        .id;
    let link = family::get(&mut conn, link).await?.expect("shared link");
    let card = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        document_id: Some(doc),
        import_ref: Some("shc-test/FamilyMemberHistory/grandfather".into()),
        ..SrcIn::new("fhir_import")
    });
    relative.notes = Some("Corrected from the card".into());
    family::ancestors::correct_from(&mut conn, &link, &relative, user, &card, "updated at the source").await?;
    drop(conn);
    let shared = |pool: sqlx::PgPool| async move {
        sqlx::query_as::<_, (i64, i64)>(
            "select (select count(*) from family_ancestor_revision),
                    (select count(*) from family_member where ancestor_id is not null and status = 'current')",
        )
        .fetch_one(&pool)
        .await
    };
    let before = shared(a.rt.pool.clone()).await?;

    let resp = post(
        &a,
        "alex",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.json());
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, a.fam.profile("lucia"), "the card moved");
    assert_eq!(
        shared(a.rt.pool.clone()).await?,
        before,
        "the move wrote no shared revision and withdrew no manual link"
    );
    let status: String = sqlx::query_scalar("select status from family_member where id = $1")
        .bind(link.id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(status, "current", "the shared link stays on Alex");
    Ok(())
}

/// A card whose relative still waits for review keeps that candidate instead of moving and
/// dismissing it: the PDF import that runs after a move never queues it again.
#[tokio::test]
async fn a_card_with_an_open_family_candidate_cannot_move() -> R {
    let a = app().await?;
    let alex = a.fam.profile("alex");
    let doc = smart_health_card(&a).await?;
    let item: Uuid = sqlx::query_scalar(
        "insert into review_item (household_id, profile_id, kind, payload, document_id)
         values ($1, $2, 'fhir_unmapped', $3, $4) returning id",
    )
    .bind(a.fam.household_id)
    .bind(alex)
    .bind(json!({"projection": "family_member", "member": {"profile_id": alex, "relationship": "MTH"}}))
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;

    let resp = post(
        &a,
        "alex",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(resp.status, StatusCode::CONFLICT, "{}", resp.json());
    let state: (Uuid, String) =
        sqlx::query_as("select d.profile_id, r.status from document d, review_item r where d.id = $1 and r.id = $2")
            .bind(doc)
            .bind(item)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(
        state,
        (alex, "open".to_owned()),
        "the card stays on Alex and the candidate stays open"
    );
    Ok(())
}

/// The lock plan and the export lock agree on what a card is, so a card without relatives moves.
#[tokio::test]
async fn a_card_without_relatives_still_moves() -> R {
    let a = app().await?;
    let doc = smart_health_card(&a).await?;
    let resp = post(
        &a,
        "alex",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.json());
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, a.fam.profile("lucia"));
    Ok(())
}

/// A FHIR file moves as in v1.0.4 while one of its relatives is current and another waits for review:
/// the file's own relative is retracted and its open item is dismissed. A grandfather a person
/// shared on Alex keeps his link, and nothing shared is written.
#[tokio::test]
async fn a_fhir_file_with_relatives_moves_without_touching_a_shared_relative() -> R {
    use ownhealth_core::family::{self, MemberIn};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let alex = a.fam.profile("alex");
    let user = a.fam.user("alex");
    let bytes = br#"{"resourceType": "Bundle", "type": "collection", "entry": []}"#;
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), bytes)?;
    let doc = create_document(
        &mut *a.rt.pool.acquire().await?,
        &NewDocument {
            filename: Some("family.json"),
            channel: "fhir",
            ..NewDocument::upload(
                a.fam.household_id,
                Some(alex),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            )
        },
    )
    .await?
    .id;
    let mut conn = a.rt.pool.acquire().await?;
    let mut grandfather = MemberIn::new(alex, "GGRFTH");
    grandfather.deceased = true;
    let manual = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(user))
    });
    let link = family::ancestors::create(&mut conn, &grandfather, &manual, "person", Some(user)).await?;
    let imported = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        document_id: Some(doc),
        import_ref: Some("synthetic-family/FamilyMemberHistory/grandfather".into()),
        ..SrcIn::new("fhir_import")
    });
    let local = family::add(&mut conn, &grandfather, &imported, "import", None, None).await?;
    drop(conn);
    let item: Uuid = sqlx::query_scalar(
        "insert into review_item (household_id, profile_id, kind, payload, document_id)
         values ($1, $2, 'fhir_unmapped', $3, $4) returning id",
    )
    .bind(a.fam.household_id)
    .bind(alex)
    .bind(json!({"projection": "family_member", "member": {"profile_id": alex, "relationship": "MTH"}}))
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    let shared = || async {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "select (select count(*) from family_ancestor), (select count(*) from family_ancestor_revision),
                    (select count(*) from family_member where ancestor_id is not null and status = 'current')",
        )
        .fetch_one(&a.rt.pool)
        .await
    };
    let before = shared().await?;

    let resp = post(
        &a,
        "alex",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.json());
    let state: (Uuid, String, String, String) = sqlx::query_as(
        "select d.profile_id, r.status, l.status, m.status
         from document d, review_item r, family_member l, family_member m
         where d.id = $1 and r.id = $2 and l.id = $3 and m.id = $4",
    )
    .bind(doc)
    .bind(item)
    .bind(local.id)
    .bind(link.id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(
        state,
        (
            a.fam.profile("lucia"),
            "dismissed".to_owned(),
            "retracted".to_owned(),
            "current".to_owned()
        )
    );
    assert_eq!(
        shared().await?,
        before,
        "the move wrote no shared revision and withdrew no manual link"
    );
    Ok(())
}

/// A job that failed while the document was on another profile leaves an open `job_failed` item that
/// names that profile. Retracting the document dismisses the item: the retraction's plan takes the
/// item's profile with the document's, before the document row, so the dismissal asks for no lock
/// out of order.
#[tokio::test]
async fn a_retraction_dismisses_a_failed_job_item_that_names_another_profile() -> R {
    let a = app().await?;
    let doc = on_lucia(&a).await?;
    let item: Uuid = sqlx::query_scalar(
        "insert into review_item (household_id, profile_id, kind, payload, document_id)
         values ($1, $2, 'job_failed', $3, $4) returning id",
    )
    .bind(a.fam.household_id)
    .bind(a.fam.profile("alex"))
    .bind(json!({"job_id": 1, "kind": "pdf.import", "attempts": 3, "error": "lease expired"}))
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    let r = post(
        &a,
        "alex",
        &format!("/documents/{doc}/retract"),
        json!({"reason": "wrong patient"}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    let status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(status, "dismissed");
    Ok(())
}

/// A lab report imported on Alex, moved to Lucía and re-imported there: deleting Lucía's profile
/// takes the document with it, and Alex keeps the readings and review items it left him, with no
/// link to the deleted file.
#[tokio::test]
async fn deleting_the_profile_a_lab_report_moved_to_keeps_the_former_profile_history() -> R {
    type Kept = (Uuid, String, Option<Uuid>, Option<Uuid>);
    let a = app().await?;
    let doc = imported(&a).await?;
    let (alex, lucia) = (a.fam.profile("alex"), a.fam.profile("lucia"));
    let r = post(
        &a,
        "alex",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    ownhealth_auth::register();
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 20, None).await?;
    let readings: Vec<(Uuid, String)> =
        sqlx::query_as("select id, status from observation where document_id = $1 and profile_id = $2 order by id")
            .bind(doc)
            .bind(alex)
            .fetch_all(&a.rt.pool)
            .await?;
    assert!(!readings.is_empty(), "the move left Alex no readings from the report");
    assert!(readings.iter().all(|(_, s)| s == "retracted"), "{readings:?}");
    let items: Vec<(Uuid, String)> =
        sqlx::query_as("select id, status from review_item where document_id = $1 and profile_id = $2 order by id")
            .bind(doc)
            .bind(alex)
            .fetch_all(&a.rt.pool)
            .await?;

    let mut tx = a.rt.pool.begin().await?;
    let res = ownhealth_auth::household::delete_profile(&mut tx, lucia).await;
    assert!(res.is_ok(), "deleting the profile the report moved to failed: {res:?}");
    tx.commit().await?;

    let gone: bool = sqlx::query_scalar("select not exists (select 1 from document where id = $1)")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert!(gone, "the moved document outlived its profile");
    let ids: Vec<Uuid> = readings.iter().map(|(id, _)| *id).collect();
    let kept: Vec<Kept> = sqlx::query_as(
        "select id, status, document_id, candidate_row_id from observation \
         where id = any($1) and profile_id = $2 order by id",
    )
    .bind(&ids)
    .bind(alex)
    .fetch_all(&a.rt.pool)
    .await?;
    let expected: Vec<Kept> = readings.into_iter().map(|(id, s)| (id, s, None, None)).collect();
    assert_eq!(kept, expected, "Alex's readings changed or went with the document");
    let ids: Vec<Uuid> = items.iter().map(|(id, _)| *id).collect();
    let kept: Vec<Kept> = sqlx::query_as(
        "select id, status, document_id, candidate_row_id from review_item \
         where id = any($1) and profile_id = $2 order by id",
    )
    .bind(&ids)
    .bind(alex)
    .fetch_all(&a.rt.pool)
    .await?;
    let expected: Vec<Kept> = items.into_iter().map(|(id, s)| (id, s, None, None)).collect();
    assert_eq!(kept, expected, "Alex's review items changed or went with the document");
    Ok(())
}

/// The guard's refusal of an UPDATE to a clinical row.
fn refused_by_guard(res: Result<sqlx::postgres::PgQueryResult, sqlx::Error>, what: &str) {
    match res {
        Err(sqlx::Error::Database(e)) => {
            assert_eq!(e.code().as_deref(), Some("23514"), "{what}: {e}");
            assert!(e.message().contains("clinical rows are immutable"), "{what}: {e}");
        }
        other => panic!("{what} was not refused by the clinical-row guard: {other:?}"),
    }
}

/// A reading keeps its document and candidate row while they exist: an UPDATE that clears either
/// is refused, directly and when another trigger runs it.
#[tokio::test]
async fn a_reading_keeps_its_document_link_while_the_document_exists() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    let obs: Uuid = sqlx::query_scalar(
        "select id from observation where document_id = $1 and candidate_row_id is not null limit 1",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    for sql in [
        "update observation set document_id = null where id = $1",
        "update observation set candidate_row_id = null where id = $1",
    ] {
        refused_by_guard(sqlx::query(sql).bind(obs).execute(&a.rt.pool).await, sql);
    }
    // The same UPDATE from another trigger, so at a trigger depth above 1.
    sqlx::query("create table guard_probe (observation_id uuid not null)")
        .execute(&a.rt.pool)
        .await?;
    sqlx::query(
        "create function guard_probe_unlink() returns trigger language plpgsql as $$ \
         begin update observation set document_id = null where id = new.observation_id; return new; end $$",
    )
    .execute(&a.rt.pool)
    .await?;
    sqlx::query(
        "create trigger guard_probe_unlink after insert on guard_probe \
         for each row execute function guard_probe_unlink()",
    )
    .execute(&a.rt.pool)
    .await?;
    let res = sqlx::query("insert into guard_probe values ($1)")
        .bind(obs)
        .execute(&a.rt.pool)
        .await;
    refused_by_guard(res, "an unlink run by another trigger");
    let linked: Option<Uuid> = sqlx::query_scalar("select document_id from observation where id = $1")
        .bind(obs)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(linked, Some(doc));
    Ok(())
}

/// Deleting a document clears its readings' document link and nothing else: when a trigger also
/// changes another column in the cascade's UPDATE, the delete is refused. Without that trigger the
/// same delete goes through and every other column of the readings stays as it was.
#[tokio::test]
async fn a_document_delete_clears_only_the_document_link_of_its_readings() -> R {
    let a = app().await?;
    let doc = imported(&a).await?;
    sqlx::query(
        "create function guard_probe_reword() returns trigger language plpgsql as $$ \
         begin new.printed_value := new.printed_value || ' (changed)'; return new; end $$",
    )
    .execute(&a.rt.pool)
    .await?;
    // Named to run before `observation_lifecycle`: BEFORE triggers run in name order.
    sqlx::query(
        "create trigger observation_a_guard_probe before update of document_id on observation \
         for each row execute function guard_probe_reword()",
    )
    .execute(&a.rt.pool)
    .await?;
    let res = sqlx::query("delete from document where id = $1")
        .bind(doc)
        .execute(&a.rt.pool)
        .await;
    refused_by_guard(res, "a cascade that also changes printed_value");

    sqlx::query("drop trigger observation_a_guard_probe on observation")
        .execute(&a.rt.pool)
        .await?;
    let before: Vec<(Uuid, Value)> = sqlx::query_as(
        "select id, to_jsonb(o) - 'document_id' - 'candidate_row_id' from observation o \
         where document_id = $1 order by id",
    )
    .bind(doc)
    .fetch_all(&a.rt.pool)
    .await?;
    assert!(!before.is_empty());
    sqlx::query("delete from document where id = $1")
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
    let ids: Vec<Uuid> = before.iter().map(|(id, _)| *id).collect();
    let after: Vec<(Uuid, Value)> = sqlx::query_as(
        "select id, to_jsonb(o) - 'document_id' - 'candidate_row_id' from observation o \
         where id = any($1) and document_id is null and candidate_row_id is null order by id",
    )
    .bind(&ids)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(after, before);
    Ok(())
}
