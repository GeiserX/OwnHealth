//! Lane C (MCP v2) data layer & REST routes: long notes, source quotations, care directives,
//! cycle records, sensitivity gating, PAT refusal (AI writes go through review), and profile deletion.

use axum::body::Body;
use http::{Method, Request, StatusCode, header};
use ownhealth_auth::household::delete_profile;
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

struct App {
    _db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    family: Family,
}

async fn app() -> anyhow::Result<App> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?;
    Ok(App {
        _db: db,
        _dir: dir,
        rt,
        family,
    })
}

async fn req_as(
    a: &App,
    user: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> anyhow::Result<(StatusCode, Value)> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user(user), None, None, "passkey").await?;
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("{COOKIE}={secret}"));
    let body = match body {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let req = builder.body(body)?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

async fn post_with_pat(a: &App, pat: &str, uri: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::post(uri)
        .header(header::AUTHORIZATION, format!("Bearer {pat}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

/// Grant `sam` a caregiver role on `alex`'s profile with `read:records` + `write:propose`
/// (and NO `read:sensitive`) so we can test sensitive gating.
async fn grant_caregiver_without_sensitive(a: &App) -> R {
    let mut c = a.rt.pool.acquire().await?;
    sqlx::query(
        "insert into profile_grant (user_id, profile_id, role, categories) \
         values ($1, $2, 'caregiver', array['read:summary', 'read:records', 'write:propose']) \
         on conflict (user_id, profile_id) do update \
         set role = 'caregiver', categories = array['read:summary', 'read:records', 'write:propose']",
    )
    .bind(a.family.user("sam"))
    .bind(a.family.profile("alex"))
    .execute(&mut *c)
    .await?;
    Ok(())
}

#[tokio::test]
async fn notes_lifecycle_current_state_quotes_and_sensitivity() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;

    // Short note > 4000 chars is rejected.
    let (s, _) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "a".repeat(4001)})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // Narrative current_state > 4000 chars is accepted (up to 24,000).
    let long_body = "x".repeat(5000);
    let (s, cs1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "current_state",
            "title": "Baseline summary",
            "body": long_body,
            "effective_at": "2026-09-15T10:00:00+02:00"
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{cs1}");
    let cs1_id = cs1["id"].as_str().expect("present in response").to_string();

    // Adding a second current_state with a stale supersedes UUID fails with 409.
    let (s, _) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "current_state",
            "body": "Updated baseline",
            "supersedes": Uuid::new_v4(),
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CONFLICT);

    // Adding a second current_state with the matching supersedes UUID supersedes the first.
    let (s, cs2) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "current_state",
            "body": "Updated baseline",
            "supersedes": cs1_id,
            "effective_at": "2026-09-16T10:00:00+02:00"
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{cs2}");
    assert_eq!(cs2["supersedes"], json!(cs1_id));

    // Seed a synthetic document + document_region src for a quote.
    let mut c = a.rt.pool.acquire().await?;
    let doc_id: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, status) \
         values ($1, $2, $3, 'synthetic-note.pdf', 'application/pdf', 128, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .bind(vec![1u8; 32])
    .fetch_one(&mut *c)
    .await?;
    let quote_src = format!("src_doc_{}", ownhealth_core::ids::token_hex(4));
    sqlx::query(
        "insert into src (id, profile_id, kind, document_id, page_no, actor_kind, actor_id, label) \
         values ($1, $2, 'document_region', $3, 1, 'user', $4, 'synthetic doc p1')",
    )
    .bind(&quote_src)
    .bind(a.family.profile("alex"))
    .bind(doc_id)
    .bind(a.family.user("alex"))
    .execute(&mut *c)
    .await?;
    drop(c);

    // Add a visit_note with a quote.
    let (s, vn) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "visit_note",
            "title": "Follow-up visit",
            "body": "Discussed follow-up labs.",
            "quotes": [{
                "src_id": quote_src,
                "page_no": 1,
                "bbox": [0.1, 0.2, 0.8, 0.3],
                "origin": "document_region",
                "quoted_text": "Synthetic excerpt from report.",
                "clipped": false
            }]
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{vn}");
    let vn_id = vn["id"].as_str().expect("present in response").to_string();
    assert_eq!(vn["quotes"].as_array().expect("present in response").len(), 1);
    assert_eq!(vn["quotes_withheld"], json!(0));

    // Listing omits body and quotes, and reports quote_count.
    let (s, listed) = req_as(&a, "alex", Method::GET, "/profiles/alex/notes", None).await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    let vn_summary = listed["items"]
        .as_array()
        .expect("present in response")
        .iter()
        .find(|i| i["id"] == json!(vn_id))
        .expect("visit_note in list");
    assert!(vn_summary.get("body").is_none());
    assert!(vn_summary.get("quotes").is_none());
    assert_eq!(vn_summary["quote_count"], json!(1));

    // Retracting the underlying document hides the quote at read time.
    let mut c = a.rt.pool.acquire().await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc_id)
        .execute(&mut *c)
        .await?;
    drop(c);
    let (s, detail_after) = req_as(&a, "alex", Method::GET, &format!("/profiles/alex/notes/{vn_id}"), None).await?;
    assert_eq!(s, StatusCode::OK, "{detail_after}");
    assert_eq!(detail_after["quotes"].as_array().expect("present in response").len(), 0);
    assert_eq!(detail_after["quotes_withheld"], json!(1));

    // Sensitive note: visible to owner, hidden from caregiver without read:sensitive.
    let (s, sens) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "title": "Private reflection",
            "body": "Synthetic private note.",
            "sensitivity": ["mental_health"]
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{sens}");
    let sens_id = sens["id"].as_str().expect("present in response").to_string();

    let (s, sam_list) = req_as(&a, "sam", Method::GET, "/profiles/alex/notes", None).await?;
    assert_eq!(s, StatusCode::OK);
    assert!(
        sam_list["items"]
            .as_array()
            .expect("present in response")
            .iter()
            .all(|i| i["id"] != json!(sens_id)),
        "sensitive note leaked to caregiver without read:sensitive"
    );
    let (s, _) = req_as(&a, "sam", Method::GET, &format!("/profiles/alex/notes/{sens_id}"), None).await?;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Correcting a sensitive note without specifying sensitivity preserves the label.
    let (s, corr) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{sens_id}/correct"),
        Some(json!({
            "kind": "note",
            "title": "Private reflection (edited)",
            "body": "Synthetic updated note.",
            "reason": "typo fix"
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{corr}");
    assert_eq!(corr["sensitivity"], json!(["mental_health"]));
    let corr_id = corr["id"].as_str().expect("present in response").to_string();

    // Retracting removes from current view, preserves in history.
    let (s, _) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{corr_id}/retract"),
        Some(json!({"reason": "no longer needed"})),
    )
    .await?;
    assert_eq!(s, StatusCode::OK);
    let (s, hist) = req_as(&a, "alex", Method::GET, "/profiles/alex/notes?lifecycle=history", None).await?;
    assert_eq!(s, StatusCode::OK);
    assert!(
        hist["items"]
            .as_array()
            .expect("present in response")
            .iter()
            .any(|i| i["id"] == json!(corr_id)),
        "retracted note missing from history"
    );
    Ok(())
}

#[tokio::test]
async fn directives_and_cycle_respect_sensitivity_pat_refusal_and_delete_profile() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;

    // Care directives: add, correct (retire), sensitive hiding.
    let (s, dir) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/directives",
        Some(json!({
            "title": "Preferred pharmacy",
            "body": "Use synthetic neighborhood pharmacy for refills.",
            "effective_on": "2026-09-01"
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{dir}");
    let dir_id = dir["id"].as_str().expect("present in response").to_string();
    assert_eq!(dir["directive_status"], json!("active"));

    let (s, retired) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/directives/{dir_id}/correct"),
        Some(json!({
            "title": "Preferred pharmacy",
            "body": "Switched to another synthetic pharmacy.",
            "status": "retired",
            "effective_on": "2026-09-15",
            "reason": "moved"
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{retired}");
    assert_eq!(retired["directive_status"], json!("retired"));
    assert_eq!(retired["supersedes"], json!(dir_id));

    let (s, sens_dir) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/directives",
        Some(json!({
            "title": "Sensitive care preference",
            "body": "Synthetic reproductive care directive.",
            "sensitivity": ["reproductive"]
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{sens_dir}");
    let sens_dir_id = sens_dir["id"].as_str().expect("present in response").to_string();

    // Caregiver without read:sensitive cannot see or read the sensitive directive.
    let (s, sam_dirs) = req_as(&a, "sam", Method::GET, "/profiles/alex/directives", None).await?;
    assert_eq!(s, StatusCode::OK);
    assert!(
        sam_dirs["items"]
            .as_array()
            .expect("present in response")
            .iter()
            .all(|i| i["id"] != json!(sens_dir_id))
    );
    let (s, _) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/directives/{sens_dir_id}"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Cycle entries: add two cycles (pinned as_of=2026-10-10).
    for payload in [
        json!({"date": "2026-09-01", "flow": "medium", "pain": 4, "symptoms": ["cramps", "fatigue"]}),
        json!({"date": "2026-09-02", "flow": "heavy", "pain": 6, "symptoms": ["cramps"]}),
        json!({"date": "2026-09-28", "flow": "none", "pain": 0}),
        json!({"date": "2026-09-29", "flow": "light", "pain": 2, "symptoms": ["headache"]}),
    ] {
        let (s, created) = req_as(&a, "alex", Method::POST, "/profiles/alex/cycle", Some(payload)).await?;
        assert_eq!(s, StatusCode::CREATED, "{created}");
        assert!(
            created["sensitivity"]
                .as_array()
                .expect("present in response")
                .contains(&json!("reproductive"))
        );
    }

    // Duplicate entry for the same date returns 409 Conflict.
    let (s, _) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "2026-09-01", "flow": "light"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CONFLICT);

    // Invalid pain or symptom returns 422.
    let (s, _) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "2026-09-05", "pain": 11})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "2026-09-05", "symptoms": ["not_a_real_symptom"]})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // Owner reads cycle list + derived starts with pinned as_of.
    let (s, cyc) = req_as(&a, "alex", Method::GET, "/profiles/alex/cycle?as_of=2026-10-10", None).await?;
    assert_eq!(s, StatusCode::OK, "{cyc}");
    let cycles = cyc["cycles"].as_array().expect("present in response");
    assert_eq!(cycles.len(), 2);
    assert_eq!(cycles[0]["start_date"], json!("2026-09-01"));
    assert_eq!(cycles[0]["start_kind"], json!("inferred"));
    assert_eq!(cycles[0]["length_days"], json!(28));
    assert_eq!(cycles[1]["start_date"], json!("2026-09-29"));
    assert_eq!(cycles[1]["start_kind"], json!("confirmed"));

    // Caregiver without read:sensitive is refused on cycle reads and writes.
    let (s, _) = req_as(&a, "sam", Method::GET, "/profiles/alex/cycle?as_of=2026-10-10", None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = req_as(
        &a,
        "sam",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "2026-09-10", "flow": "light"})),
    )
    .await?;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // PATs are refused on REST write routes so AI writes must go through the MCP review queue.
    let mut c = a.rt.pool.acquire().await?;
    let pat = create_token(
        &mut c,
        &TokenIn {
            user_id: a.family.user("alex"),
            label: "assistant",
            scopes: ["read:records", "read:sensitive", "write:propose"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            profile_ids: vec![a.family.profile("alex")],
            default_profile: Some(a.family.profile("alex")),
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?
    .plaintext;
    drop(c);
    for (uri, payload) in [
        ("/profiles/alex/notes", json!({"kind": "note", "body": "ai write"})),
        (
            "/profiles/alex/directives",
            json!({"title": "ai", "body": "ai directive"}),
        ),
        ("/profiles/alex/cycle", json!({"date": "2026-09-12", "flow": "light"})),
    ] {
        let (s, _) = post_with_pat(&a, &pat, uri, payload).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "PAT must be refused on {uri}");
    }

    // Deleting the profile cleans up notes, quotes, directives, and cycle entries cleanly.
    let mut tx = a.rt.pool.begin().await?;
    delete_profile(&mut tx, a.family.profile("alex")).await?;
    tx.commit().await?;
    Ok(())
}
