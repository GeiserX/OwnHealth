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

/// Grant `sam` a guardian role on `alex`'s profile with `read:records` (so Sam can write
/// non-sensitive records) and NO `read:sensitive`.
async fn grant_guardian_without_sensitive(a: &App) -> R {
    let mut c = a.rt.pool.acquire().await?;
    sqlx::query(
        "insert into profile_grant (user_id, profile_id, role, categories) \
         values ($1, $2, 'guardian', array['read:summary', 'read:records']) \
         on conflict (user_id, profile_id) do update \
         set role = 'guardian', categories = array['read:summary', 'read:records']",
    )
    .bind(a.family.user("sam"))
    .bind(a.family.profile("alex"))
    .execute(&mut *c)
    .await?;
    Ok(())
}

#[tokio::test]
async fn quote_visibility_uses_canonical_document_sensitivity() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;

    let mut c = a.rt.pool.acquire().await?;
    let doc_id: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, status) \
         values ($1, $2, $3, 'proc.pdf', 'application/pdf', 128, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .bind(vec![7u8; 32])
    .fetch_one(&mut *c)
    .await?;
    let src_id = format!("src_proc_{}", ownhealth_core::ids::token_hex(4));
    sqlx::query(
        "insert into src (id, profile_id, kind, document_id, page_no, actor_kind, actor_id, label) \
         values ($1, $2, 'document_region', $3, 1, 'user', $4, 'proc quote')",
    )
    .bind(&src_id)
    .bind(a.family.profile("alex"))
    .bind(doc_id)
    .bind(a.family.user("alex"))
    .execute(&mut *c)
    .await?;
    // Only sensitive fact on the document is a `procedure` (not observation/condition/note).
    sqlx::query(
        "insert into procedure (profile_id, text, src_id, sensitivity, fhir) \
         values ($1, 'Synthetic procedure', $2, array['reproductive'], '{}'::jsonb)",
    )
    .bind(a.family.profile("alex"))
    .bind(&src_id)
    .execute(&mut *c)
    .await?;
    drop(c);

    let (s, note) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "title": "Follow-up",
            "body": "Synthetic non-sensitive note quoting sensitive procedure doc.",
            "quotes": [{
                "src_id": src_id,
                "page_no": 1,
                "origin": "document_region",
                "quoted_text": "Sensitive procedure excerpt.",
            }],
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{note:?}");
    let note_id = note["id"].as_str().expect("note id");

    // Caregiver without read:sensitive must not receive the quote.
    let (s, sam_view) = req_as(&a, "sam", Method::GET, &format!("/profiles/alex/notes/{note_id}"), None).await?;
    assert_eq!(s, StatusCode::OK, "{sam_view:?}");
    assert_eq!(sam_view["quotes"].as_array().map(Vec::len), Some(0));
    assert_eq!(sam_view["quotes_withheld"], json!(1));

    // Owner with read:sensitive still receives the quote.
    let (s, alex_view) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/notes/{note_id}"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{alex_view:?}");
    assert_eq!(alex_view["quotes"].as_array().map(Vec::len), Some(1));
    assert_eq!(alex_view["quotes_withheld"], json!(0));
    Ok(())
}

#[tokio::test]
async fn list_notes_visit_id_filter_hides_sensitive_visit() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;

    let mut c = a.rt.pool.acquire().await?;
    let src_id = format!("src_vis_{}", ownhealth_core::ids::token_hex(4));
    sqlx::query(
        "insert into src (id, kind, profile_id, actor_kind, label) \
         values ($1, 'manual', $2, 'user', 'visit src')",
    )
    .bind(&src_id)
    .bind(a.family.profile("alex"))
    .execute(&mut *c)
    .await?;
    let sens_visit_id: Uuid = sqlx::query_scalar(
        "insert into encounter (profile_id, reason_text, src_id, sensitivity, fhir) \
         values ($1, 'Synthetic sensitive visit', $2, array['mental_health'], '{}'::jsonb) returning id",
    )
    .bind(a.family.profile("alex"))
    .bind(&src_id)
    .fetch_one(&mut *c)
    .await?;
    drop(c);

    let (s, note) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "visit_note",
            "body": "Synthetic non-sensitive note linked to a sensitive visit.",
            "visit_id": sens_visit_id,
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{note:?}");
    let note_id = note["id"].as_str().expect("note id");

    // Caregiver without read:sensitive must get the same empty answer for a sensitive visit
    // as for a nonexistent visit.
    let missing_visit_id = Uuid::new_v4();
    let (s1, by_sens) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes?visit_id={sens_visit_id}"),
        None,
    )
    .await?;
    let (s2, by_missing) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes?visit_id={missing_visit_id}"),
        None,
    )
    .await?;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(by_sens, by_missing);
    assert_eq!(by_sens["items"].as_array().map(Vec::len), Some(0));

    // Owner with read:sensitive can filter by the sensitive visit.
    let (s3, alex_list) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/notes?visit_id={sens_visit_id}"),
        None,
    )
    .await?;
    assert_eq!(s3, StatusCode::OK);
    assert!(
        alex_list["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|i| i["id"] == json!(note_id))
    );
    Ok(())
}

#[tokio::test]
async fn correct_and_retract_note_hide_sensitive_status_from_unprivileged_writer() -> R {
    let a = app().await?;
    grant_guardian_without_sensitive(&a).await?;

    let (s, n1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Synthetic sensitive v1.",
            "sensitivity": ["mental_health"],
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{n1:?}");
    let n1_id = n1["id"].as_str().expect("n1 id");

    // Supersede n1 -> n2, so n1 is superseded and n2 is current.
    let (s, n2) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{n1_id}/correct"),
        Some(json!({
            "kind": "note",
            "body": "Synthetic sensitive v2.",
            "reason": "update",
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{n2:?}");
    let n2_id = n2["id"].as_str().expect("n2 id");

    let missing_id = Uuid::new_v4().to_string();
    let payload = json!({
        "kind": "note",
        "body": "Unauthorized correction attempt.",
        "reason": "probe",
    });

    let (s_missing, b_missing) = req_as(
        &a,
        "sam",
        Method::POST,
        &format!("/profiles/alex/notes/{missing_id}/correct"),
        Some(payload.clone()),
    )
    .await?;
    assert_eq!(s_missing, StatusCode::NOT_FOUND, "{b_missing:?}");

    for hidden_id in [n1_id, n2_id] {
        let (s, body) = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("/profiles/alex/notes/{hidden_id}/correct"),
            Some(payload.clone()),
        )
        .await?;
        assert_eq!(s, s_missing, "status leaked for note {hidden_id}: {body:?}");
        assert_eq!(body, b_missing, "body leaked for note {hidden_id}");
    }

    let retract_payload = json!({"reason": "probe"});
    let (sr_missing, br_missing) = req_as(
        &a,
        "sam",
        Method::POST,
        &format!("/profiles/alex/notes/{missing_id}/retract"),
        Some(retract_payload.clone()),
    )
    .await?;
    assert_eq!(sr_missing, StatusCode::NOT_FOUND, "{br_missing:?}");
    for hidden_id in [n1_id, n2_id] {
        let (s, body) = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("/profiles/alex/notes/{hidden_id}/retract"),
            Some(retract_payload.clone()),
        )
        .await?;
        assert_eq!(s, sr_missing, "retract status leaked for note {hidden_id}: {body:?}");
        assert_eq!(body, br_missing, "retract body leaked for note {hidden_id}");
    }
    Ok(())
}

#[tokio::test]
async fn correct_and_retract_directive_hide_sensitive_status_from_unprivileged_writer() -> R {
    let a = app().await?;
    grant_guardian_without_sensitive(&a).await?;

    let (s, d1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/directives",
        Some(json!({
            "title": "Sensitive directive v1",
            "body": "Synthetic sensitive directive.",
            "sensitivity": ["mental_health"],
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{d1:?}");
    let d1_id = d1["id"].as_str().expect("d1 id");

    let (s, d2) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/directives/{d1_id}/correct"),
        Some(json!({
            "title": "Sensitive directive v2",
            "body": "Synthetic sensitive directive updated.",
            "reason": "update",
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{d2:?}");
    let d2_id = d2["id"].as_str().expect("d2 id");

    let missing_id = Uuid::new_v4().to_string();
    let payload = json!({
        "title": "Probe",
        "body": "Unauthorized correction attempt.",
        "reason": "probe",
    });
    let (s_missing, b_missing) = req_as(
        &a,
        "sam",
        Method::POST,
        &format!("/profiles/alex/directives/{missing_id}/correct"),
        Some(payload.clone()),
    )
    .await?;
    assert_eq!(s_missing, StatusCode::NOT_FOUND, "{b_missing:?}");

    for hidden_id in [d1_id, d2_id] {
        let (s, body) = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("/profiles/alex/directives/{hidden_id}/correct"),
            Some(payload.clone()),
        )
        .await?;
        assert_eq!(s, s_missing, "status leaked for directive {hidden_id}: {body:?}");
        assert_eq!(body, b_missing, "body leaked for directive {hidden_id}");
    }

    let retract_payload = json!({"reason": "probe"});
    let (sr_missing, br_missing) = req_as(
        &a,
        "sam",
        Method::POST,
        &format!("/profiles/alex/directives/{missing_id}/retract"),
        Some(retract_payload.clone()),
    )
    .await?;
    assert_eq!(sr_missing, StatusCode::NOT_FOUND, "{br_missing:?}");
    for hidden_id in [d1_id, d2_id] {
        let (s, body) = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("/profiles/alex/directives/{hidden_id}/retract"),
            Some(retract_payload.clone()),
        )
        .await?;
        assert_eq!(
            s, sr_missing,
            "retract status leaked for directive {hidden_id}: {body:?}"
        );
        assert_eq!(body, br_missing, "retract body leaked for directive {hidden_id}");
    }
    Ok(())
}

#[tokio::test]
async fn correct_cycle_preserves_existing_sensitivity_when_omitted() -> R {
    let a = app().await?;

    let (s, created) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({
            "date": "2026-09-05",
            "flow": "medium",
            "sensitivity": ["reproductive", "mental_health"],
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{created:?}");
    let id1 = created["id"].as_str().expect("cycle id");
    assert_eq!(created["sensitivity"], json!(["reproductive", "mental_health"]));

    // Omitting `sensitivity` preserves existing labels.
    let (s, corr1) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/cycle/{id1}/correct"),
        Some(json!({
            "date": "2026-09-05",
            "flow": "heavy",
            "reason": "flow adjustment",
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{corr1:?}");
    assert_eq!(corr1["sensitivity"], json!(["reproductive", "mental_health"]));
    let id2 = corr1["id"].as_str().expect("cycle id2");

    // Supplying an explicit list replaces them (always keeping `reproductive`).
    let (s, corr2) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/cycle/{id2}/correct"),
        Some(json!({
            "date": "2026-09-05",
            "flow": "light",
            "sensitivity": ["reproductive"],
            "reason": "narrow labels",
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{corr2:?}");
    assert_eq!(corr2["sensitivity"], json!(["reproductive"]));
    Ok(())
}

#[tokio::test]
async fn concurrent_duplicate_day_cycle_writes_return_conflict() -> R {
    use chrono::NaiveDate;
    use ownhealth_core::Error;
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::private_records::{CycleEntryIn, add_cycle_entry, correct_cycle_entry};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let pool = a.rt.pool.clone();
    let user_id = a.family.user("alex");
    let profile_id = a.family.profile("alex");
    let principal = Principal::session(user_id, a.family.household_id);
    let d1 = NaiveDate::from_ymd_opt(2026, 10, 1).expect("valid date");
    let d2 = NaiveDate::from_ymd_opt(2026, 10, 2).expect("valid date");
    let d3 = NaiveDate::from_ymd_opt(2026, 10, 3).expect("valid date");

    // 1. Concurrent add_cycle_entry for the same date.
    let mut tx1 = pool.begin().await?;
    let perm1 = effective_permission(&mut tx1, &principal, profile_id).await?;
    let input1 = CycleEntryIn {
        profile_id,
        date: d1,
        flow: Some("medium".into()),
        pain: None,
        symptoms: Vec::new(),
        note: None,
        sensitivity: Vec::new(),
    };
    let _row1 = add_cycle_entry(
        &mut tx1,
        &perm1,
        &input1,
        &SrcRef::New(SrcIn {
            profile_id: Some(profile_id),
            ..SrcIn::manual(Some(user_id))
        }),
        "person",
    )
    .await?;

    let pool2 = pool.clone();
    let input2 = input1.clone();
    let principal2 = principal.clone();
    let handle = tokio::spawn(async move {
        let mut tx2 = pool2.begin().await.expect("begin tx2");
        let perm2 = effective_permission(&mut tx2, &principal2, profile_id)
            .await
            .expect("auth tx2");
        add_cycle_entry(
            &mut tx2,
            &perm2,
            &input2,
            &SrcRef::New(SrcIn {
                profile_id: Some(profile_id),
                ..SrcIn::manual(Some(user_id))
            }),
            "person",
        )
        .await
    });

    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    tx1.commit().await?;
    let res = handle.await?;
    assert!(
        matches!(res, Err(Error::Lifecycle(_))),
        "concurrent add_cycle_entry should return Error::Lifecycle, got {res:?}"
    );

    // 2. Concurrent correct_cycle_entry moving onto a date being concurrently inserted.
    let mut tx_seed = pool.begin().await?;
    let perm_seed = effective_permission(&mut tx_seed, &principal, profile_id).await?;
    let existing = add_cycle_entry(
        &mut tx_seed,
        &perm_seed,
        &CycleEntryIn {
            profile_id,
            date: d2,
            flow: Some("light".into()),
            pain: None,
            symptoms: Vec::new(),
            note: None,
            sensitivity: Vec::new(),
        },
        &SrcRef::New(SrcIn {
            profile_id: Some(profile_id),
            ..SrcIn::manual(Some(user_id))
        }),
        "person",
    )
    .await?;
    tx_seed.commit().await?;

    let mut tx3 = pool.begin().await?;
    let perm3 = effective_permission(&mut tx3, &principal, profile_id).await?;
    let _row3 = add_cycle_entry(
        &mut tx3,
        &perm3,
        &CycleEntryIn {
            profile_id,
            date: d3,
            flow: Some("heavy".into()),
            pain: None,
            symptoms: Vec::new(),
            note: None,
            sensitivity: Vec::new(),
        },
        &SrcRef::New(SrcIn {
            profile_id: Some(profile_id),
            ..SrcIn::manual(Some(user_id))
        }),
        "person",
    )
    .await?;

    let pool4 = pool.clone();
    let existing_id = existing.id;
    let principal4 = principal.clone();
    let handle2 = tokio::spawn(async move {
        let mut tx4 = pool4.begin().await.expect("begin tx4");
        let perm4 = effective_permission(&mut tx4, &principal4, profile_id)
            .await
            .expect("auth tx4");
        correct_cycle_entry(
            &mut tx4,
            &perm4,
            existing_id,
            &CycleEntryIn {
                profile_id,
                date: d3,
                flow: Some("medium".into()),
                pain: None,
                symptoms: Vec::new(),
                note: None,
                sensitivity: Vec::new(),
            },
            None,
            &SrcRef::New(SrcIn {
                profile_id: Some(profile_id),
                ..SrcIn::manual(Some(user_id))
            }),
            "person",
            "date fix",
        )
        .await
    });

    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    tx3.commit().await?;
    let res2 = handle2.await?;
    assert!(
        matches!(res2, Err(Error::Lifecycle(_))),
        "concurrent correct_cycle_entry should return Error::Lifecycle, got {res2:?}"
    );
    Ok(())
}

#[tokio::test]
async fn list_cycle_audit_includes_derived_cycle_entries() -> R {
    let a = app().await?;

    let (s, e1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "2026-08-01", "flow": "medium"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e1:?}");
    let id1 = e1["id"].as_str().expect("id1").to_string();

    let (s, e2) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "2026-09-01", "flow": "medium"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e2:?}");
    let id2 = e2["id"].as_str().expect("id2").to_string();

    // Filter to September only; `cycles` in the response still derives from August too.
    let (s, list) = req_as(
        &a,
        "alex",
        Method::GET,
        "/profiles/alex/cycle?from=2026-09-01&as_of=2026-09-10",
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{list:?}");
    assert_eq!(list["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(list["cycles"].as_array().map(Vec::len), Some(2));

    let mut c = a.rt.pool.acquire().await?;
    let audited: Vec<String> = sqlx::query_scalar(
        "select resource_ids from audit_event \
         where profile_id = $1 and action = 'read' and resource_type = 'cycle_entry' \
         order by id desc limit 1",
    )
    .bind(a.family.profile("alex"))
    .fetch_one(&mut *c)
    .await?;
    assert!(audited.contains(&id1), "audit missing derived entry {id1}: {audited:?}");
    assert!(
        audited.contains(&id2),
        "audit missing selected entry {id2}: {audited:?}"
    );
    assert_eq!(audited.len(), 2, "audit ids should be deduped: {audited:?}");
    Ok(())
}

#[tokio::test]
async fn note_rejects_nul_in_lang_and_attach_to() -> R {
    let a = app().await?;

    let (s, body) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Synthetic body.", "lang": "en\u{0000}us"})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body:?}");

    let (s, body) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Synthetic body.", "attach_to": "doc\u{0000}1"})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body:?}");

    // On correction, invalid lang must fail with 400 and leave the prior note current.
    let (s, created) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Original synthetic body."})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{created:?}");
    let note_id = created["id"].as_str().expect("note id");

    let (s, body) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{note_id}/correct"),
        Some(json!({
            "kind": "note",
            "body": "Corrected body.",
            "lang": "es\u{0000}ES",
            "reason": "typo",
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body:?}");

    let (s, still_current) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/notes/{note_id}"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{still_current:?}");
    assert_eq!(still_current["status"], json!("current"));
    Ok(())
}

#[tokio::test]
async fn list_notes_filters_lifecycle_and_utc_date_bounds() -> R {
    let a = app().await?;

    let (s, n1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Late UTC Sep 1.",
            "effective_at": "2026-09-01T23:30:00Z",
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{n1:?}");
    let id1 = n1["id"].as_str().expect("id1");

    let (s, n2) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Early UTC Sep 2.",
            "effective_at": "2026-09-02T00:30:00Z",
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{n2:?}");
    let id2 = n2["id"].as_str().expect("id2");

    // Supersede n1 so it moves to history.
    let (s, n1_v2) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{id1}/correct"),
        Some(json!({
            "kind": "note",
            "body": "Late UTC Sep 1 v2.",
            "effective_at": "2026-09-01T23:45:00Z",
            "reason": "edit",
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{n1_v2:?}");
    let id1_v2 = n1_v2["id"].as_str().expect("id1_v2");

    // Date-bounded current list returns only Sep 2 note.
    let (s, sep2) = req_as(
        &a,
        "alex",
        Method::GET,
        "/profiles/alex/notes?from=2026-09-02&to=2026-09-02",
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{sep2:?}");
    let ids: Vec<&str> = sep2["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert_eq!(ids, vec![id2]);

    // History returns only superseded n1.
    let (s, hist) = req_as(&a, "alex", Method::GET, "/profiles/alex/notes?lifecycle=history", None).await?;
    assert_eq!(s, StatusCode::OK, "{hist:?}");
    let hist_ids: Vec<&str> = hist["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert_eq!(hist_ids, vec![id1]);

    // All on Sep 1 returns both n1 and n1_v2.
    let (s, sep1_all) = req_as(
        &a,
        "alex",
        Method::GET,
        "/profiles/alex/notes?lifecycle=all&from=2026-09-01&to=2026-09-01",
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{sep1_all:?}");
    let sep1_ids: Vec<&str> = sep1_all["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert!(
        sep1_ids.contains(&id1) && sep1_ids.contains(&id1_v2) && sep1_ids.len() == 2,
        "{sep1_ids:?}"
    );
    Ok(())
}
