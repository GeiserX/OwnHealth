//! Lane C (MCP v2) data layer & REST routes: long notes, source quotations, care directives,
//! cycle records, sensitivity gating, PAT refusal (AI writes go through review), and profile deletion.

use anyhow::Context;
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
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).with_context(|| format!("{uri} returned invalid JSON ({status})"))?
    };
    Ok((status, body))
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

async fn grant_note_document_text(a: &App) -> R {
    sqlx::query(
        "update profile_grant set categories = array_append(categories, 'read:documents_text') \
         where user_id = $1 and profile_id = $2",
    )
    .bind(a.family.user("sam"))
    .bind(a.family.profile("alex"))
    .execute(&a.rt.pool)
    .await?;
    Ok(())
}

async fn seed_quote_page(conn: &mut sqlx::PgConnection, doc: Uuid, text: &str) -> R {
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, text_content) \
         values ($1, 1, 595, 842, true, $2)",
    )
    .bind(doc)
    .bind(text)
    .execute(conn)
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
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
         values ($1, $2, $3, 'synthetic-note.pdf', 'application/pdf', 128, 1, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .bind(vec![1u8; 32])
    .fetch_one(&mut *c)
    .await?;
    seed_quote_page(&mut c, doc_id, "Synthetic excerpt from report.").await?;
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
    assert!(vn.get("quotes_withheld").is_none());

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
    assert!(detail_after.get("quotes_withheld").is_none());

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
    grant_note_document_text(&a).await?;

    let mut c = a.rt.pool.acquire().await?;
    let doc_id: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
         values ($1, $2, $3, 'proc.pdf', 'application/pdf', 128, 1, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .bind(vec![7u8; 32])
    .fetch_one(&mut *c)
    .await?;
    seed_quote_page(&mut c, doc_id, "Sensitive procedure excerpt.").await?;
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
    assert!(sam_view.get("quotes_withheld").is_none());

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
    assert!(alex_view.get("quotes_withheld").is_none());
    Ok(())
}

#[tokio::test]
async fn a_note_hides_a_shared_relative_whose_ancestor_is_sensitive() -> R {
    use ownhealth_core::family::{MemberIn, ancestors};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let alex = a.family.profile("alex");
    // the sensitivity of a shared relative is its ancestor's, not its own row's
    let mut ancestor = MemberIn::new(alex, "GGRFTH");
    ancestor.deceased = true;
    ancestor.sensitivity = vec!["mental_health".into()];
    let src = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(None)
    });
    let shared = ancestors::create(
        &mut *a.rt.pool.acquire().await?,
        &ancestor,
        &src,
        "person",
        Some(a.family.user("alex")),
    )
    .await?;
    let (s, note) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Synthetic note about a shared relative.",
            "relative_ids": [shared.id],
        })),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{note:?}");
    let uri = format!("/profiles/alex/notes/{}", note["id"].as_str().expect("note id"));
    let (s, own) = req_as(&a, "alex", Method::GET, &uri, None).await?;
    assert_eq!(s, StatusCode::OK, "{own:?}");
    assert_eq!(own["relative_ids"], json!([shared.id]));
    let (s, shown) = req_as(&a, "sam", Method::GET, &uri, None).await?;
    assert_eq!(s, StatusCode::OK, "{shown:?}");
    assert_eq!(shown["relative_ids"], json!([]), "{shown}");
    Ok(())
}

/// Create a deceased shared relative of Alex, sensitive or not.
async fn shared_relative_of_alex(a: &App, sensitivity: &[&str]) -> anyhow::Result<Uuid> {
    use ownhealth_core::family::{MemberIn, ancestors};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let alex = a.family.profile("alex");
    let mut ancestor = MemberIn::new(alex, "GGRFTH");
    ancestor.deceased = true;
    ancestor.sensitivity = sensitivity.iter().map(|s| (*s).to_string()).collect();
    let src = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(None)
    });
    let shared = ancestors::create(
        &mut *a.rt.pool.acquire().await?,
        &ancestor,
        &src,
        "person",
        Some(a.family.user("alex")),
    )
    .await?;
    Ok(shared.id)
}

#[tokio::test]
async fn a_note_links_the_relatives_the_family_list_shows_to_the_same_reader() -> R {
    use std::collections::BTreeSet;
    let a = app().await?;
    let plain_shared = shared_relative_of_alex(&a, &[]).await?.to_string();
    let sensitive_shared = shared_relative_of_alex(&a, &["mental_health"]).await?.to_string();
    let mut relatives = vec![plain_shared.clone(), sensitive_shared.clone()];
    for body in [
        json!({"relationship": "FTH"}),
        json!({"relationship": "MTH", "linked_profile": "carmen"}),
        json!({"relationship": "SIS", "sensitivity": ["mental_health"]}),
    ] {
        let (s, row) = req_as(&a, "alex", Method::POST, "/profiles/alex/family", Some(body)).await?;
        assert_eq!(s, StatusCode::CREATED, "{row}");
        relatives.push(row["id"].as_str().expect("relative id").to_owned());
    }
    let (local, linked, local_sensitive) = (relatives[2].clone(), relatives[3].clone(), relatives[4].clone());
    let (s, note) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Synthetic note about relatives.", "relative_ids": relatives})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{note:?}");
    let note_uri = format!("/profiles/alex/notes/{}", note["id"].as_str().expect("note id"));

    // (grant categories, emergency grant, the relatives this reader should see)
    let with_sensitive = vec!["read:summary", "read:records", "read:sensitive"];
    let cases = [
        (
            with_sensitive.clone(),
            false,
            vec![&plain_shared, &sensitive_shared, &local, &linked, &local_sensitive],
        ),
        (with_sensitive, true, vec![&local, &linked, &local_sensitive]),
        (vec!["read:summary", "read:records"], true, vec![&local, &linked]),
    ];
    for (categories, emergency, expected) in cases {
        sqlx::query(
            "insert into profile_grant (user_id, profile_id, role, categories, break_glass, expires_at) \
             values ($1, $2, 'viewer', $3, $4, case when $4 then now() + interval '14 days' end) \
             on conflict (user_id, profile_id) do update set role = 'viewer', categories = $3, \
             break_glass = $4, expires_at = case when $4 then now() + interval '14 days' end",
        )
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(&categories)
        .bind(emergency)
        .execute(&a.rt.pool)
        .await?;
        let (s, family) = req_as(&a, "sam", Method::GET, "/profiles/alex/family", None).await?;
        assert_eq!(s, StatusCode::OK, "{family}");
        let listed: BTreeSet<String> = family["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["id"].as_str().map(str::to_owned))
            .filter(|id| relatives.contains(id))
            .collect();
        let (s, shown) = req_as(&a, "sam", Method::GET, &note_uri, None).await?;
        assert_eq!(s, StatusCode::OK, "{shown}");
        let linked_ids: BTreeSet<String> = shown["relative_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        let want: BTreeSet<String> = expected.into_iter().cloned().collect();
        assert_eq!(listed, want, "family list, {categories:?} emergency={emergency}");
        assert_eq!(linked_ids, want, "note links, {categories:?} emergency={emergency}");
    }
    Ok(())
}

#[tokio::test]
async fn a_note_cannot_link_a_sensitive_shared_relative_without_read_sensitive() -> R {
    let a = app().await?;
    grant_guardian_without_sensitive(&a).await?;
    let plain_shared = shared_relative_of_alex(&a, &[]).await?;
    let sensitive_shared = shared_relative_of_alex(&a, &["mental_health"]).await?;
    let post = |relative: Uuid| json!({"kind": "note", "body": "Synthetic note about a shared relative.", "relative_ids": [relative]});
    let (s, body) = req_as(
        &a,
        "sam",
        Method::POST,
        "/profiles/alex/notes",
        Some(post(sensitive_shared)),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
    let (s, body) = req_as(
        &a,
        "sam",
        Method::POST,
        "/profiles/alex/notes",
        Some(post(plain_shared)),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert_eq!(body["relative_ids"], json!([plain_shared]), "{body}");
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
    use ownhealth_core::private_records::{CycleEntryIn, add_cycle_entry};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let pool = a.rt.pool.clone();
    let user_id = a.family.user("alex");
    let profile_id = a.family.profile("alex");
    let principal = Principal::session(user_id, a.family.household_id);
    let d1 = NaiveDate::from_ymd_opt(2026, 10, 1).expect("valid date");
    let mut tx1 = pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx1)
        .await?;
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

    wait_for_blocked_query(&pool, blocker, "insert into cycle_entry").await?;
    tx1.commit().await?;
    let res = handle.await?;
    assert!(
        matches!(res, Err(Error::Lifecycle(_))),
        "concurrent add_cycle_entry should return Error::Lifecycle, got {res:?}"
    );

    Ok(())
}

#[tokio::test]
async fn concurrent_cycle_correction_conflicts_and_restores_original() -> R {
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
    let d2 = NaiveDate::from_ymd_opt(2026, 10, 2).expect("valid date");
    let d3 = NaiveDate::from_ymd_opt(2026, 10, 3).expect("valid date");

    // Correct an entry onto a date being concurrently inserted.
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
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx3)
        .await?;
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
        let result = correct_cycle_entry(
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
        .await;
        tx4.rollback().await.expect("roll back losing correction");
        result
    });

    wait_for_blocked_query(&pool, blocker, "insert into cycle_entry").await?;
    tx3.commit().await?;
    let res2 = handle2.await?;
    assert!(
        matches!(res2, Err(Error::Lifecycle(_))),
        "concurrent correct_cycle_entry should return Error::Lifecycle, got {res2:?}"
    );
    let status: String = sqlx::query_scalar("select status from cycle_entry where id = $1")
        .bind(existing_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(status, "current");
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

#[tokio::test]
async fn supersedes_links_use_predecessor_visibility() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;

    for (path, fields) in [
        (
            "/profiles/alex/notes",
            json!({"kind": "note", "body": "Synthetic note"}),
        ),
        (
            "/profiles/alex/directives",
            json!({"title": "Synthetic directive", "body": "Synthetic preference"}),
        ),
    ] {
        let mut initial = fields.clone();
        initial["sensitivity"] = json!(["reproductive"]);
        let (status, initial) = req_as(&a, "alex", Method::POST, path, Some(initial)).await?;
        assert_eq!(status, StatusCode::CREATED, "{initial}");
        let hidden_id = initial["id"].as_str().expect("predecessor id");

        let mut correction = fields.clone();
        correction["sensitivity"] = json!([]);
        correction["reason"] = json!("Synthetic correction");
        let (status, next) = req_as(
            &a,
            "alex",
            Method::POST,
            &format!("{path}/{hidden_id}/correct"),
            Some(correction.clone()),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{next}");
        let visible_id = next["id"].as_str().expect("successor id");
        let (status, _) = req_as(&a, "sam", Method::GET, &format!("{path}/{hidden_id}"), None).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, next) = req_as(
            &a,
            "alex",
            Method::POST,
            &format!("{path}/{visible_id}/correct"),
            Some(correction),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{next}");
        let latest_id = next["id"].as_str().expect("latest id");

        for (user, expected_predecessor) in [("sam", Value::Null), ("alex", json!(hidden_id))] {
            let (status, detail) = req_as(&a, user, Method::GET, &format!("{path}/{visible_id}"), None).await?;
            assert_eq!(status, StatusCode::OK, "{detail}");
            assert_eq!(detail["supersedes"], expected_predecessor, "{user} detail at {path}");

            // The predecessor falls outside the default lifecycle filter but its handle is still public.
            let (status, current) = req_as(&a, user, Method::GET, path, None).await?;
            assert_eq!(status, StatusCode::OK, "{current}");
            assert_eq!(current["items"][0]["id"], latest_id);
            assert_eq!(current["items"][0]["supersedes"], visible_id);

            let (status, versions) = req_as(&a, user, Method::GET, &format!("{path}?lifecycle=all"), None).await?;
            assert_eq!(status, StatusCode::OK, "{versions}");
            let row = versions["items"]
                .as_array()
                .expect("items")
                .iter()
                .find(|row| row["id"] == visible_id)
                .expect("visible version");
            assert_eq!(row["supersedes"], expected_predecessor, "{user} list at {path}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn private_record_search_filters_reject_nul() -> R {
    let a = app().await?;
    for (path, filter) in [
        ("/profiles/alex/notes", "kind=note"),
        ("/profiles/alex/directives", "status=active"),
    ] {
        let (status, body) = req_as(&a, "alex", Method::GET, &format!("{path}?{filter}%00"), None).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
        let (status, _) = req_as(&a, "alex", Method::GET, &format!("{path}?{filter}"), None).await?;
        assert_eq!(status, StatusCode::OK, "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn correct_directive_preserves_retired_status_unless_explicitly_changed() -> R {
    let a = app().await?;
    let path = "/profiles/alex/directives";
    let (status, retired) = req_as(
        &a,
        "alex",
        Method::POST,
        path,
        Some(json!({"title": "Synthetic preference", "body": "Original text", "status": "retired"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{retired}");
    let id = retired["id"].as_str().expect("directive id");

    let mut correction = json!({"title": "Synthetic preference", "body": "Updated text", "reason": "Wording"});
    let (status, corrected) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("{path}/{id}/correct"),
        Some(correction.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{corrected}");
    assert_eq!(corrected["directive_status"], "retired");
    let id = corrected["id"].as_str().expect("corrected directive id");

    correction["status"] = json!("active");
    let (status, active) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("{path}/{id}/correct"),
        Some(correction),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{active}");
    assert_eq!(active["directive_status"], "active");
    Ok(())
}

async fn quoted_note(a: &App, doc_type: &str, flags: Value) -> anyhow::Result<(Uuid, Uuid)> {
    quoted_note_of_kind(a, doc_type, flags, "note").await
}

async fn quoted_note_of_kind(a: &App, doc_type: &str, flags: Value, kind: &str) -> anyhow::Result<(Uuid, Uuid)> {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let profile_id = a.family.profile("alex");
    let mut bytes = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
    bytes.extend_from_slice(format!("\n% Synthetic fixture {}\n", Uuid::new_v4()).as_bytes());
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile_id), &bytes)?;
    let doc_id: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status, flags) \
         values ($1, $2, decode($3, 'hex'), 'synthetic-quote.pdf', 'application/pdf', $6, 1, $4, 'active', $5) returning id",
    )
    .bind(a.family.household_id)
    .bind(profile_id)
    .bind(sha)
    .bind(doc_type)
    .bind(flags)
    .bind(i64::try_from(bytes.len())?)
    .fetch_one(&a.rt.pool)
    .await?;
    seed_quote_page(
        &mut *a.rt.pool.acquire().await?,
        doc_id,
        "Synthetic excerpt. Hidden lab quote. Visible record quote.",
    )
    .await?;
    let run: Uuid = sqlx::query_scalar(
        "insert into extraction_run (document_id, extractor, extractor_version, config_hash, status) \
         values ($1, 'synthetic', '1', decode('01', 'hex'), 'done') returning id",
    )
    .bind(doc_id)
    .fetch_one(&a.rt.pool)
    .await?;
    let candidate: Uuid = sqlx::query_scalar(
        "insert into candidate_row (extraction_run_id, page_no, bbox, cells, row_conf) \
         values ($1, 1, array[0.1, 0.2, 0.8, 0.3]::real[], '{}'::jsonb, 1) returning id",
    )
    .bind(run)
    .fetch_one(&a.rt.pool)
    .await?;
    let src = create_src(
        &mut *a.rt.pool.acquire().await?,
        &SrcIn {
            profile_id: Some(profile_id),
            document_id: Some(doc_id),
            page_no: Some(1),
            extraction_run_id: Some(run),
            candidate_row_id: Some(candidate),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    let (status, note) = req_as(
        a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": kind, "body": "Synthetic note",
            "quotes": [{"src_id": src, "page_no": 1, "quoted_text": "Synthetic excerpt."}]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{note}");
    assert_eq!(note["quotes"][0]["quoted_text"], "Synthetic excerpt.");
    Ok((doc_id, note["id"].as_str().expect("note id").parse()?))
}

async fn retract_quoted_document(a: &App, doc_id: Uuid) -> R {
    let (status, body) = req_as(
        a,
        "alex",
        Method::POST,
        &format!("/documents/{doc_id}/retract"),
        Some(json!({"reason": "Withdraw synthetic report"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

async fn correct_note_without_quotes(a: &App, note_id: Uuid) -> R {
    let (status, corrected) = req_as(
        a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{note_id}/correct"),
        Some(json!({"kind": "note", "body": "Updated synthetic note", "reason": "Update synthetic note"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{corrected}");
    assert_eq!(corrected["supersedes"], json!(note_id));
    assert_eq!(corrected["quotes"], json!([]));
    Ok(())
}

#[tokio::test]
async fn cr287_note_can_be_corrected_after_its_quoted_document_is_retracted() -> R {
    let a = app().await?;
    let (doc_id, note_id) = quoted_note(&a, "other", json!({})).await?;
    retract_quoted_document(&a, doc_id).await?;
    let (status, withdrawn) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/notes/{note_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{withdrawn}");
    assert_eq!(withdrawn["quotes"], json!([]));
    correct_note_without_quotes(&a, note_id).await
}

#[tokio::test]
async fn cr287_current_state_can_be_replaced_after_its_quoted_document_is_retracted() -> R {
    let a = app().await?;
    let (doc_id, note_id) = quoted_note_of_kind(&a, "other", json!({}), "current_state").await?;
    retract_quoted_document(&a, doc_id).await?;

    let (status, replacement) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "current_state", "body": "Updated synthetic note", "supersedes": note_id})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{replacement}");
    assert_eq!(replacement["supersedes"], json!(note_id));
    assert_eq!(replacement["quotes"], json!([]));
    Ok(())
}

#[tokio::test]
async fn cr287_note_can_be_corrected_after_its_quoted_document_moves_to_another_profile() -> R {
    let a = app().await?;
    let (doc_id, note_id) = quoted_note(&a, "other", json!({})).await?;
    let (status, moved) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/documents/{doc_id}/assign"),
        Some(json!({"profile": "lucia"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["profile"], "lucia");
    correct_note_without_quotes(&a, note_id).await
}

#[tokio::test]
async fn cgm_flagged_note_quotes_require_wearables_scope() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    grant_note_document_text(&a).await?;
    let (_, note_id) = quoted_note(&a, "other", json!({"cgm_csv": true})).await?;
    let path = format!("/profiles/alex/notes/{note_id}");
    let unlinked_id = unlinked_note(&a).await?;
    let (status, note) = req_as(&a, "sam", Method::GET, &path, None).await?;
    let (unlinked_status, unlinked) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes/{unlinked_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{note}");
    assert_eq!(unlinked_status, StatusCode::OK, "{unlinked}");
    assert_eq!(note["quotes"], json!([]));
    assert_eq!(note["quotes"], unlinked["quotes"]);
    assert_eq!(note.get("quotes_withheld"), unlinked.get("quotes_withheld"));
    assert!(note.get("quotes_withheld").is_none());

    sqlx::query("update profile_grant set categories = categories || array['read:wearables'] where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let (status, note) = req_as(&a, "sam", Method::GET, &path, None).await?;
    assert_eq!(status, StatusCode::OK, "{note}");
    assert_eq!(note["quotes"][0]["quoted_text"], "Synthetic excerpt.");
    Ok(())
}

#[tokio::test]
async fn deleting_a_profile_removes_quotes_from_moved_documents() -> R {
    let a = app().await?;
    let (doc_id, note_id) = quoted_note(&a, "other", json!({})).await?;
    let src_id: String = sqlx::query_scalar(
        "update note_quote set bbox = array[72.13, 104.22, 93.46, 114.58]::real[] \
         where note_id = $1 returning src_id",
    )
    .bind(note_id)
    .fetch_one(&a.rt.pool)
    .await?;
    sqlx::query("update src set label = 'LabNorte · synthetic report' where id = $1")
        .bind(&src_id)
        .execute(&a.rt.pool)
        .await?;
    let source_path = format!("/sources/{src_id}");
    let (status, source) = req_as(&a, "alex", Method::GET, &source_path, None).await?;
    assert_eq!(status, StatusCode::OK, "{source}");
    assert_eq!(source["label"], "LabNorte · synthetic report");
    assert_eq!(source["location"]["page"], 1);
    let destination = a.family.profile("sam");
    let mut move_tx = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(
        &mut move_tx,
        &a.rt.blobs,
        doc_id,
        destination,
        a.family.user("alex"),
        None,
    )
    .await?;
    move_tx.commit().await?;

    let path = format!("/profiles/alex/notes/{note_id}");
    let (status, note) = req_as(&a, "alex", Method::GET, &path, None).await?;
    assert_eq!(status, StatusCode::OK, "{note}");
    assert_eq!(note["quotes"], json!([]));
    let quoted_document: Uuid = sqlx::query_scalar("select document_id from note_quote where note_id = $1")
        .bind(note_id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(quoted_document, doc_id);

    let mut tx = a.rt.pool.begin().await?;
    delete_profile(&mut tx, destination).await?;
    tx.commit().await?;
    let expected = req_as(&a, "alex", Method::GET, "/sources/src_neverexisted", None).await?;
    assert_eq!(expected.0, StatusCode::NOT_FOUND);
    let actual = req_as(&a, "alex", Method::GET, &source_path, None).await?;
    assert_eq!(actual, expected, "deleted source exposed metadata");
    let stored: Option<Value> = sqlx::query_scalar("select to_jsonb(q) from note_quote q where note_id = $1")
        .bind(note_id)
        .fetch_optional(&a.rt.pool)
        .await?;
    assert!(stored.is_none(), "detached quote still stored: {stored:?}");
    let detached: bool = sqlx::query_scalar(
        "select document_id is null and extraction_run_id is null and candidate_row_id is null \
         and label is null and bbox is null and page_no is null from src where id = $1",
    )
    .bind(src_id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert!(detached);
    let (status, note) = req_as(&a, "alex", Method::GET, &path, None).await?;
    assert_eq!(status, StatusCode::OK, "{note}");
    assert_eq!(note["body"], "Synthetic note");
    assert_eq!(note["quotes"], json!([]));
    correct_note_without_quotes(&a, note_id).await
}

async fn wait_for_blocked_query(pool: &sqlx::PgPool, blocker: i32, prefix: &str) -> R {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "select exists (select from pg_stat_activity where datname = current_database() \
                 and query like $1 || '%' and $2 = any(pg_blocking_pids(pid)))",
            )
            .bind(prefix)
            .bind(blocker)
            .fetch_one(pool)
            .await?;
            if blocked {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("{prefix} did not block on backend {blocker}"))?
}

#[tokio::test]
async fn concurrent_first_current_state_note_returns_conflict() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::notes::{NoteIn, add_note};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let user_id = a.family.user("alex");
    let principal = Principal::session(user_id, a.family.household_id);
    let input: NoteIn = serde_json::from_value(json!({
        "profile_id": profile_id, "kind": "current_state", "body": "Synthetic baseline"
    }))?;
    let src = SrcRef::New(SrcIn {
        profile_id: Some(profile_id),
        ..SrcIn::manual(Some(user_id))
    });
    let mut first = a.rt.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *first)
        .await?;
    let perm = effective_permission(&mut first, &principal, profile_id).await?;
    let winner = add_note(
        &mut first,
        &a.rt.blobs,
        &perm,
        &ownhealth_core::testing::OpensEverySource,
        &input,
        &src,
        None,
        true,
    )
    .await?;

    let request = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "current_state", "body": "Competing baseline"})),
    );
    let release = async {
        wait_for_blocked_query(&a.rt.pool, blocker, "insert into note").await?;
        Ok::<_, anyhow::Error>(first.commit().await?)
    };
    let ((status, body), ()) = tokio::try_join!(request, release)?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (_, list) = req_as(&a, "alex", Method::GET, "/profiles/alex/notes?kind=current_state", None).await?;
    assert_eq!(list["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(list["items"][0]["id"], json!(winner.note.id));
    Ok(())
}

#[tokio::test]
async fn list_cycle_uses_one_snapshot_and_audits_the_read_start() -> R {
    use chrono::{DateTime, Utc};
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::private_records::{CycleEntryIn, correct_cycle_entry};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let (status, original) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "2026-09-01", "flow": "medium"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{original}");
    let original_id = original["id"].as_str().expect("entry id").parse()?;
    let profile_id = a.family.profile("alex");
    let user_id = a.family.user("alex");

    let pool = &a.rt.pool;
    let mut correction = pool.begin().await?;
    sqlx::query("lock table cycle_entry in access exclusive mode")
        .execute(&mut *correction)
        .await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *correction)
        .await?;
    let perm = effective_permission(
        &mut correction,
        &Principal::session(user_id, a.family.household_id),
        profile_id,
    )
    .await?;
    let input: CycleEntryIn = serde_json::from_value(json!({
        "profile_id": profile_id, "date": "2026-09-01", "flow": "none"
    }))?;
    let corrected = correct_cycle_entry(
        &mut correction,
        &perm,
        original_id,
        &input,
        None,
        &SrcRef::New(SrcIn {
            profile_id: Some(profile_id),
            ..SrcIn::manual(Some(user_id))
        }),
        "person",
        "Corrected flow",
    )
    .await?;

    let uri = "/profiles/alex/cycle?from=2026-09-01&as_of=2026-09-10";
    let asked = req_as(&a, "alex", Method::GET, uri, None);
    let release = async {
        wait_for_blocked_query(pool, blocker, "select id, profile_id, entry_date").await?;
        let waiting_at: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()").fetch_one(pool).await?;
        correction.commit().await?;
        Ok::<_, anyhow::Error>(waiting_at)
    };
    let ((status, list), waiting_at) = tokio::try_join!(asked, release)?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"][0]["id"], json!(original_id), "{list}");
    assert_eq!(list["cycles"][0]["entry_ids"], json!([original_id]), "{list}");
    let (ids, read_at): (Vec<String>, DateTime<Utc>) = sqlx::query_as(
        "select resource_ids, ts from audit_event where action = 'read' and resource_type = 'cycle_entry' order by id desc limit 1",
    ).fetch_one(pool).await?;
    assert_eq!(ids, [original_id.to_string()]);
    assert!(read_at <= waiting_at, "{read_at} > {waiting_at}");

    let (status, next) = req_as(&a, "alex", Method::GET, uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(next["items"][0]["id"], json!(corrected.id));
    assert_eq!(next["cycles"], json!([]));
    Ok(())
}

#[tokio::test]
async fn note_writes_reject_cross_profile_sources() -> R {
    use ownhealth_core::Error;
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::notes::{NoteCorrection, NoteIn, add_note, correct_note};

    let a = app().await?;
    let (same, foreign) = scoped_manual_sources(&a).await?;
    let pid = a.family.profile("alex");
    let principal = Principal::session(a.family.user("alex"), a.family.household_id);
    let input: NoteIn = serde_json::from_value(json!({
        "profile_id": pid, "kind": "note", "body": "Synthetic note"
    }))?;
    let mut seed = a.rt.pool.begin().await?;
    let perm = effective_permission(&mut seed, &principal, pid).await?;
    let old = add_note(
        &mut seed,
        &a.rt.blobs,
        &perm,
        &ownhealth_core::testing::OpensEverySource,
        &input,
        &same,
        None,
        true,
    )
    .await?;
    seed.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let add = add_note(
        &mut tx,
        &a.rt.blobs,
        &perm,
        &ownhealth_core::testing::OpensEverySource,
        &input,
        &foreign,
        None,
        true,
    )
    .await;
    tx.rollback().await?;
    let mut tx = a.rt.pool.begin().await?;
    let correct = correct_note(
        &mut tx,
        &a.rt.blobs,
        &perm,
        &ownhealth_core::testing::OpensEverySource,
        old.note.id,
        NoteCorrection {
            input: &input,
            sensitivity_override: None,
            reason: "Correction",
            keep_quotes: false,
            sources: None,
        },
        &foreign,
        true,
    )
    .await;
    tx.rollback().await?;
    assert!(
        matches!(add, Err(Error::Provenance(_))) && matches!(correct, Err(Error::Provenance(_))),
        "wrong source accepted: add={add:?}, correct={correct:?}"
    );
    Ok(())
}

#[tokio::test]
async fn directive_and_cycle_writes_reject_cross_profile_sources() -> R {
    use ownhealth_core::Error;
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::private_records::{
        CycleEntryIn, DirectiveIn, add_cycle_entry, add_directive, correct_cycle_entry, correct_directive,
    };

    let a = app().await?;
    let (same, foreign) = scoped_manual_sources(&a).await?;
    let pid = a.family.profile("alex");
    let principal = Principal::session(a.family.user("alex"), a.family.household_id);
    let directive: DirectiveIn = serde_json::from_value(json!({
        "profile_id": pid, "title": "Synthetic directive", "body": "Synthetic preference",
    }))?;
    let mut cycle: CycleEntryIn = serde_json::from_value(json!({
        "profile_id": pid, "date": "2026-09-01", "flow": "medium",
    }))?;
    let mut seed = a.rt.pool.begin().await?;
    let perm = effective_permission(&mut seed, &principal, pid).await?;
    let old_directive = add_directive(&mut seed, &perm, &directive, &same, "person").await?;
    let old_cycle = add_cycle_entry(&mut seed, &perm, &cycle, &same, "person").await?;
    seed.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let add_d = add_directive(&mut tx, &perm, &directive, &foreign, "person").await;
    tx.rollback().await?;
    let mut tx = a.rt.pool.begin().await?;
    let correct_d = correct_directive(
        &mut tx,
        &perm,
        old_directive.id,
        &directive,
        None,
        &foreign,
        "person",
        "Correction",
    )
    .await;
    tx.rollback().await?;
    cycle.date = cycle.date.succ_opt().expect("next date");
    let mut tx = a.rt.pool.begin().await?;
    let add_c = add_cycle_entry(&mut tx, &perm, &cycle, &foreign, "person").await;
    tx.rollback().await?;
    let mut tx = a.rt.pool.begin().await?;
    let correct_c = correct_cycle_entry(
        &mut tx,
        &perm,
        old_cycle.id,
        &cycle,
        None,
        &foreign,
        "person",
        "Correction",
    )
    .await;
    tx.rollback().await?;
    assert!(
        matches!(add_d, Err(Error::Provenance(_)))
            && matches!(correct_d, Err(Error::Provenance(_)))
            && matches!(add_c, Err(Error::Provenance(_)))
            && matches!(correct_c, Err(Error::Provenance(_))),
        "wrong source accepted: add directive={add_d:?}, correct directive={correct_d:?}, add cycle={add_c:?}, correct cycle={correct_c:?}"
    );
    Ok(())
}

async fn scoped_manual_sources(
    a: &App,
) -> anyhow::Result<(ownhealth_core::provenance::SrcRef, ownhealth_core::provenance::SrcRef)> {
    use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
    let mut c = a.rt.pool.acquire().await?;
    let mut src = SrcIn {
        profile_id: Some(a.family.profile("alex")),
        ..SrcIn::manual(None)
    };
    let same = create_src(&mut c, &src).await?;
    src.profile_id = Some(a.family.profile("sam"));
    let foreign = create_src(&mut c, &src).await?;
    Ok((SrcRef::Id(same), SrcRef::Id(foreign)))
}

async fn unlinked_note(a: &App) -> anyhow::Result<Uuid> {
    let (status, note) = req_as(
        a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Synthetic note"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{note}");
    Ok(note["id"].as_str().expect("note id").parse()?)
}

#[tokio::test]
async fn cr287_note_excerpts_require_document_text_scope_to_read_or_replace() -> R {
    let a = app().await?;
    grant_guardian_without_sensitive(&a).await?;
    let (doc_id, note_id) = quoted_note(&a, "other", json!({})).await?;
    let (status, doc) = req_as(&a, "sam", Method::GET, &format!("/documents/{doc_id}"), None).await?;
    assert_eq!(status, StatusCode::OK, "{doc}");

    let notes = "/profiles/alex/notes";
    let path = format!("{notes}/{note_id}");
    let correction = format!("{path}/correct");
    let input = json!({"kind": "note", "body": "Updated synthetic note", "reason": "Update synthetic note"});
    let (status, detail) = req_as(&a, "sam", Method::GET, &path, None).await?;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["body"], "Synthetic note");
    assert_eq!(detail["quotes"], json!([]));

    let (status, list) = req_as(&a, "sam", Method::GET, notes, None).await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"][0]["id"], json!(note_id));
    assert_eq!(list["items"][0]["quote_count"], 0);
    let (status, denied) = req_as(&a, "sam", Method::POST, &correction, Some(input.clone())).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    assert_eq!(denied["detail"]["code"], "insufficient_scope");

    grant_note_document_text(&a).await?;
    let (status, detail) = req_as(&a, "sam", Method::GET, &path, None).await?;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["quotes"][0]["quoted_text"], "Synthetic excerpt.");
    let (status, list) = req_as(&a, "sam", Method::GET, notes, None).await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"][0]["quote_count"], 1);
    let (status, replaced) = req_as(&a, "sam", Method::POST, &correction, Some(input)).await?;
    assert_eq!(status, StatusCode::CREATED, "{replaced}");
    assert_eq!(replaced["supersedes"], json!(note_id));
    Ok(())
}

#[tokio::test]
async fn note_list_counts_only_quotes_that_the_reader_can_open() -> R {
    let a = app().await?;
    ownhealth_core::access::set_genome_switches(
        &mut *a.rt.pool.acquire().await?,
        a.family.profile("alex"),
        Some(true),
        None,
    )
    .await?;
    grant_caregiver_without_sensitive(&a).await?;
    grant_note_document_text(&a).await?;
    let unlinked_id = unlinked_note(&a).await?;
    let mut linked_ids = Vec::new();
    for (kind, flags) in [
        ("other", json!({"cgm_csv": true})),
        ("lab_report", json!({})),
        ("genomics", json!({})),
        ("other", json!({"sensitive": true})),
    ] {
        linked_ids.push(quoted_note(&a, kind, flags).await?.1);
    }
    for (reader, visible_count) in [("sam", 0), ("alex", 1)] {
        let (status, list) = req_as(&a, reader, Method::GET, "/profiles/alex/notes", None).await?;
        assert_eq!(status, StatusCode::OK, "{list}");
        let items = list["items"].as_array().expect("items");
        let item = |id| items.iter().find(|item| item["id"] == json!(id)).expect("note");
        assert_eq!(item(unlinked_id)["quote_count"], 0);
        for linked_id in &linked_ids {
            assert_eq!(
                item(*linked_id)["quote_count"],
                visible_count,
                "{reader}: {}",
                item(*linked_id)
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn limited_writer_cannot_distinguish_hidden_current_state_from_no_head() -> R {
    let a = app().await?;
    grant_guardian_without_sensitive(&a).await?;
    let unlinked_id = unlinked_note(&a).await?;
    let uri = "/profiles/alex/notes";
    let body = |supersedes: Option<Uuid>| json!({"kind": "current_state", "body": "Synthetic current state", "supersedes": supersedes});
    let absent = req_as(&a, "sam", Method::POST, uri, Some(body(None))).await?;
    let absent_with_id = req_as(&a, "sam", Method::POST, uri, Some(body(Some(unlinked_id)))).await?;
    let (status, hidden) = req_as(
        &a,
        "alex",
        Method::POST,
        uri,
        Some(json!({"kind": "current_state", "body": "Synthetic private head", "sensitivity": ["mental_health"]})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{hidden}");
    let hidden_id = hidden["id"].as_str().expect("current state id").parse()?;
    let hidden_without_id = req_as(&a, "sam", Method::POST, uri, Some(body(None))).await?;
    let wrong_id = req_as(&a, "sam", Method::POST, uri, Some(body(Some(unlinked_id)))).await?;
    let exact_id = req_as(&a, "sam", Method::POST, uri, Some(body(Some(hidden_id)))).await?;

    // Sam cannot start one (no read:sensitive), and a hidden one reads as none: every answer is
    // the same refusal, which says why.
    assert_eq!(absent, hidden_without_id);
    assert_eq!(absent.0, StatusCode::FORBIDDEN, "{}", absent.1);
    assert_eq!(absent, absent_with_id);
    assert_eq!(absent, wrong_id);
    assert_eq!(absent, exact_id);
    let (_, current) = req_as(&a, "alex", Method::GET, "/profiles/alex/notes?kind=current_state", None).await?;
    assert_eq!(current["items"][0]["id"], hidden["id"]);

    let (status, visible) = req_as(&a, "alex", Method::POST, uri, Some(body(Some(hidden_id)))).await?;
    assert_eq!(status, StatusCode::CREATED, "{visible}");
    let visible_id = visible["id"].as_str().expect("current state id").parse()?;
    let (status, updated) = req_as(&a, "sam", Method::POST, uri, Some(body(Some(visible_id)))).await?;
    assert_eq!(status, StatusCode::CREATED, "{updated}");
    assert_eq!(updated["supersedes"], visible["id"]);
    Ok(())
}

fn quote_payload(src_id: &str) -> Value {
    json!({
        "kind": "note", "body": "Synthetic note",
        "quotes": [{"src_id": src_id, "page_no": 1, "quoted_text": "Synthetic excerpt."}]
    })
}

#[tokio::test]
async fn cr287_quote_writes_require_document_text_scope() -> R {
    let a = app().await?;
    grant_guardian_without_sensitive(&a).await?;
    let (_, note_id) = quoted_note(&a, "other", json!({})).await?;
    let src: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
        .bind(note_id)
        .fetch_one(&a.rt.pool)
        .await?;

    let uri = "/profiles/alex/notes";
    let matching = quote_payload(&src);
    let mut absent = matching.clone();
    absent["quotes"][0]["quoted_text"] = json!("Not on this page");
    let denied = req_as(&a, "sam", Method::POST, uri, Some(matching)).await?;
    assert_eq!(denied.0, StatusCode::FORBIDDEN, "{}", denied.1);
    assert_eq!(denied.1["detail"]["code"], "insufficient_scope");
    let denied_absent = req_as(&a, "sam", Method::POST, uri, Some(absent)).await?;
    assert_eq!(denied_absent, denied);

    let (status, created) = req_as(
        &a,
        "sam",
        Method::POST,
        uri,
        Some(json!({"kind": "note", "body": "Synthetic note"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["quotes"], json!([]));
    Ok(())
}

#[tokio::test]
async fn quote_writes_hide_unreadable_and_inactive_document_sources() -> R {
    let a = app().await?;
    ownhealth_core::access::set_genome_switches(
        &mut *a.rt.pool.acquire().await?,
        a.family.profile("alex"),
        Some(true),
        None,
    )
    .await?;
    grant_guardian_without_sensitive(&a).await?;
    grant_note_document_text(&a).await?;
    let uri = "/profiles/alex/notes";
    let unlinked_id = unlinked_note(&a).await?;
    let unlinked_source: String = sqlx::query_scalar("select src_id from note where id = $1")
        .bind(unlinked_id)
        .fetch_one(&a.rt.pool)
        .await?;
    let mut hidden_sources = Vec::new();
    for (kind, flags) in [
        ("other", json!({"cgm_csv": true})),
        ("lab_report", json!({})),
        ("genomics", json!({})),
        ("other", json!({"sensitive": true})),
    ] {
        let (_, note_id) = quoted_note(&a, kind, flags).await?;
        let src_id: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
            .bind(note_id)
            .fetch_one(&a.rt.pool)
            .await?;
        hidden_sources.push(src_id);
    }

    let (doc_id, visible_note) = quoted_note(&a, "other", json!({})).await?;
    let visible_source: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
        .bind(visible_note)
        .fetch_one(&a.rt.pool)
        .await?;
    let (status, visible) = req_as(&a, "sam", Method::POST, uri, Some(quote_payload(&visible_source))).await?;
    assert_eq!(status, StatusCode::CREATED, "{visible}");
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc_id)
        .execute(&a.rt.pool)
        .await?;
    hidden_sources.push(visible_source);

    let missing = req_as(&a, "sam", Method::POST, uri, Some(quote_payload(&unlinked_source))).await?;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    for src_id in hidden_sources {
        let body = quote_payload(&src_id);
        let denied = req_as(&a, "sam", Method::POST, uri, Some(body.clone())).await?;
        assert_eq!(denied, missing, "quote creation revealed {src_id}");
        let mut correction = body;
        correction["reason"] = json!("Synthetic correction");
        let denied = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("{uri}/{unlinked_id}/correct"),
            Some(correction),
        )
        .await?;
        assert_eq!(denied, missing, "quote correction revealed {src_id}");
    }
    Ok(())
}

#[tokio::test]
async fn quote_source_with_nul_is_bad_input() -> R {
    let a = app().await?;
    let (_, note_id) = quoted_note(&a, "other", json!({})).await?;
    let src_id: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
        .bind(note_id)
        .fetch_one(&a.rt.pool)
        .await?;
    let (status, error) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(quote_payload(&format!("{src_id}\0"))),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
    assert!(error.to_string().contains("quote.src_id"), "{error}");
    Ok(())
}

#[tokio::test]
async fn hidden_note_history_head_does_not_reveal_a_visible_predecessor() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::notes::note_history;
    use ownhealth_core::testing::OpensEverySource;

    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let visible = unlinked_note(&a).await?;
    let (status, hidden) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{visible}/correct"),
        Some(
            json!({"kind":"note", "body":"Synthetic note", "reason":"Classification", "sensitivity":["mental_health"]}),
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{hidden}");
    let hidden_id = hidden["id"].as_str().expect("note id").parse()?;
    let mut conn = a.rt.pool.acquire().await?;
    let reader = Principal::session(a.family.user("sam"), a.family.household_id);
    let owner = Principal::session(a.family.user("alex"), a.family.household_id);
    let reader = effective_permission(&mut conn, &reader, a.family.profile("alex")).await?;
    let owner = effective_permission(&mut conn, &owner, a.family.profile("alex")).await?;
    assert_eq!(
        note_history(&mut conn, &reader, &OpensEverySource, visible)
            .await?
            .len(),
        1
    );
    assert!(
        note_history(&mut conn, &reader, &OpensEverySource, hidden_id)
            .await?
            .is_empty()
    );
    assert_eq!(
        note_history(&mut conn, &owner, &OpensEverySource, hidden_id)
            .await?
            .len(),
        2
    );
    Ok(())
}

#[tokio::test]
async fn hidden_directive_history_head_does_not_reveal_a_visible_predecessor() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::private_records::directive_history;

    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let uri = "/profiles/alex/directives";
    let (status, visible) = req_as(
        &a,
        "alex",
        Method::POST,
        uri,
        Some(json!({"title":"Preference", "body":"Synthetic directive"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{visible}");
    let visible_id: Uuid = visible["id"].as_str().expect("directive id").parse()?;
    let (status, hidden) = req_as(
        &a, "alex", Method::POST, &format!("{uri}/{visible_id}/correct"),
        Some(json!({"title":"Preference", "body":"Synthetic directive", "reason":"Classification", "sensitivity":["mental_health"]})),
    ).await?;
    assert_eq!(status, StatusCode::CREATED, "{hidden}");
    let hidden_id = hidden["id"].as_str().expect("directive id").parse()?;
    let mut conn = a.rt.pool.acquire().await?;
    let reader = Principal::session(a.family.user("sam"), a.family.household_id);
    let owner = Principal::session(a.family.user("alex"), a.family.household_id);
    let reader = effective_permission(&mut conn, &reader, a.family.profile("alex")).await?;
    let owner = effective_permission(&mut conn, &owner, a.family.profile("alex")).await?;
    assert_eq!(directive_history(&mut conn, &reader, visible_id).await?.len(), 1);
    assert!(directive_history(&mut conn, &reader, hidden_id).await?.is_empty());
    assert_eq!(directive_history(&mut conn, &owner, hidden_id).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn http_source_hides_moved_document_without_audit_row() -> R {
    let a = app().await?;
    let (doc_id, note_id) = quoted_note(&a, "other", json!({})).await?;
    let src_id: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
        .bind(note_id)
        .fetch_one(&a.rt.pool)
        .await?;

    // Make alex an Alex-only caller by removing alex's viewer grant on sam.
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("sam"))
        .execute(&a.rt.pool)
        .await?;

    let (ok_status, ok_body) = req_as(&a, "alex", Method::GET, &format!("/sources/{src_id}"), None).await?;
    assert_eq!(ok_status, StatusCode::OK, "{ok_body}");

    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(a.family.profile("sam"))
        .bind(doc_id)
        .execute(&a.rt.pool)
        .await?;

    let before: i64 = sqlx::query_scalar("select count(*) from audit_event where tool = 'GET /api/sources'")
        .fetch_one(&a.rt.pool)
        .await?;
    let missing = req_as(&a, "alex", Method::GET, "/sources/src_neverexisted", None).await?;
    let moved = req_as(&a, "alex", Method::GET, &format!("/sources/{src_id}"), None).await?;
    let moved_text = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/sources/{src_id}?include_text=true"),
        None,
    )
    .await?;
    let after: i64 = sqlx::query_scalar("select count(*) from audit_event where tool = 'GET /api/sources'")
        .fetch_one(&a.rt.pool)
        .await?;

    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert_eq!(moved, missing);
    assert_eq!(moved_text, missing);
    assert_eq!(after, before, "failed source lookup must write no read audit row");
    Ok(())
}

#[tokio::test]
async fn visible_quotes_are_renumbered_without_revealing_hidden_positions() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    grant_note_document_text(&a).await?;

    let (_, lab_note) = quoted_note(&a, "lab_report", json!({})).await?;
    let lab_src: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
        .bind(lab_note)
        .fetch_one(&a.rt.pool)
        .await?;
    let (_, other_note) = quoted_note(&a, "other", json!({})).await?;
    let other_src: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
        .bind(other_note)
        .fetch_one(&a.rt.pool)
        .await?;

    let (status, two_quote_note) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note", "body": "Synthetic note",
            "quotes": [
                {"src_id": lab_src, "page_no": 1, "quoted_text": "Hidden lab quote"},
                {"src_id": other_src, "page_no": 1, "quoted_text": "Visible record quote"}
            ]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{two_quote_note}");
    let two_id = two_quote_note["id"].as_str().expect("note id");

    let (status, single_quote_note) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note", "body": "Synthetic note",
            "quotes": [
                {"src_id": other_src, "page_no": 1, "quoted_text": "Visible record quote"}
            ]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{single_quote_note}");
    let single_id = single_quote_note["id"].as_str().expect("note id");

    let (s1, d1) = req_as(&a, "sam", Method::GET, &format!("/profiles/alex/notes/{two_id}"), None).await?;
    let (s2, d2) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes/{single_id}"),
        None,
    )
    .await?;
    assert_eq!(s1, StatusCode::OK, "{d1}");
    assert_eq!(s2, StatusCode::OK, "{d2}");
    let q1 = d1["quotes"].as_array().expect("quotes");
    let q2 = d2["quotes"].as_array().expect("quotes");
    assert_eq!(q1.len(), 1);
    assert_eq!(q2.len(), 1);
    assert_eq!(q1[0]["position"], 0);
    assert_eq!(q1[0]["position"], q2[0]["position"]);
    assert_eq!(q1[0]["src_id"], other_src);

    let (sa, da) = req_as(&a, "alex", Method::GET, &format!("/profiles/alex/notes/{two_id}"), None).await?;
    assert_eq!(sa, StatusCode::OK, "{da}");
    let qa = da["quotes"].as_array().expect("quotes");
    assert_eq!(qa.len(), 2);
    assert_eq!(qa[0]["position"], 0);
    assert_eq!(qa[1]["position"], 1);
    Ok(())
}

#[tokio::test]
async fn hidden_successor_omits_correction_reason_on_note_and_directive() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;

    let note_v1 = unlinked_note(&a).await?;
    let (status, _) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{note_v1}/correct"),
        Some(json!({
            "kind": "note", "body": "Protected update",
            "reason": "Sensitive note reason",
            "sensitivity": ["mental_health"]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);

    let (status, dir_v1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/directives",
        Some(json!({"title": "Preference", "body": "Initial directive"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{dir_v1}");
    let dir_v1_id = dir_v1["id"].as_str().expect("directive id");
    let (status, _) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/directives/{dir_v1_id}/correct"),
        Some(json!({
            "title": "Preference", "body": "Protected directive",
            "reason": "Sensitive directive reason",
            "sensitivity": ["mental_health"]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);

    let (sn, dn) = req_as(&a, "sam", Method::GET, &format!("/profiles/alex/notes/{note_v1}"), None).await?;
    assert_eq!(sn, StatusCode::OK, "{dn}");
    assert!(
        dn["status_reason"].is_null(),
        "hidden note successor leaked reason: {dn}"
    );

    let (sd, dd) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/directives/{dir_v1_id}"),
        None,
    )
    .await?;
    assert_eq!(sd, StatusCode::OK, "{dd}");
    assert!(
        dd["status_reason"].is_null(),
        "hidden directive successor leaked reason: {dd}"
    );

    let (_, owner_n) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/notes/{note_v1}"),
        None,
    )
    .await?;
    assert_eq!(owner_n["status_reason"], "Sensitive note reason");
    let (_, owner_d) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/directives/{dir_v1_id}"),
        None,
    )
    .await?;
    assert_eq!(owner_d["status_reason"], "Sensitive directive reason");

    let note_v1_src = owner_n["src"].as_str().expect("note src");
    let dir_v1_src = owner_d["src"].as_str().expect("directive src");

    let (sns, dns) = req_as(&a, "sam", Method::GET, &format!("/sources/{note_v1_src}"), None).await?;
    assert_eq!(sns, StatusCode::OK, "{dns}");
    assert_eq!(dns["facts"][0]["status"], "superseded", "{dns}");
    assert!(
        dns["facts"][0]["status_reason"].is_null(),
        "hidden note successor leaked reason via /api/sources: {dns}"
    );

    let (sds, dds) = req_as(&a, "sam", Method::GET, &format!("/sources/{dir_v1_src}"), None).await?;
    assert_eq!(sds, StatusCode::OK, "{dds}");
    assert_eq!(dds["facts"][0]["status"], "superseded", "{dds}");
    assert!(
        dds["facts"][0]["status_reason"].is_null(),
        "hidden directive successor leaked reason via /api/sources: {dds}"
    );

    let (ons, odn) = req_as(&a, "alex", Method::GET, &format!("/sources/{note_v1_src}"), None).await?;
    assert_eq!(ons, StatusCode::OK, "{odn}");
    assert_eq!(odn["facts"][0]["status_reason"], "Sensitive note reason");

    let (ods, odd) = req_as(&a, "alex", Method::GET, &format!("/sources/{dir_v1_src}"), None).await?;
    assert_eq!(ods, StatusCode::OK, "{odd}");
    assert_eq!(odd["facts"][0]["status_reason"], "Sensitive directive reason");
    Ok(())
}

#[tokio::test]
async fn http_source_resolves_directive_and_cycle_as_current() -> R {
    let a = app().await?;
    let (status, dir) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/directives",
        Some(json!({"title": "Preference", "body": "Synthetic directive"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{dir}");
    let dir_src = dir["src"].as_str().expect("directive src");

    let (status, cyc) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "2026-09-02", "flow": "light"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{cyc}");
    let cyc_src = cyc["src"].as_str().expect("cycle src");

    for (src, table) in [(dir_src, "care_directive"), (cyc_src, "cycle_entry")] {
        let (st, body) = req_as(&a, "alex", Method::GET, &format!("/sources/{src}"), None).await?;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "current", "{body}");
        assert_eq!(body["facts"][0]["table"], table, "{body}");
        assert_eq!(body["facts"][0]["status"], "current", "{body}");
    }
    Ok(())
}

#[tokio::test]
async fn cr287_page_quotes_match_whole_words_and_preserve_source_text() -> R {
    let a = app().await?;
    let (doc_id, note_id) = quoted_note(&a, "other", json!({})).await?;
    let src: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
        .bind(note_id)
        .fetch_one(&a.rt.pool)
        .await?;
    sqlx::query("update document_page set text_content = $2 where document_id = $1 and page_no = 1")
        .bind(doc_id)
        .bind("Result: nonreactive\nRepeat:\tnegative.")
        .execute(&a.rt.pool)
        .await?;

    let create = |text: &str| {
        req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({
                "kind": "note", "body": "Synthetic note",
                "quotes": [{"src_id": src, "page_no": 1, "quoted_text": text}]
            })),
        )
    };
    let (status, denied) = create("reactive").await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{denied}");
    assert_eq!(
        denied["detail"]["message"],
        "quote quoted_text must match whole words on the cited page."
    );
    for (requested, stored) in [
        ("nonreactive", "nonreactive"),
        ("Result: nonreactive", "Result: nonreactive"),
        ("nonreactive  Repeat:\nnegative", "nonreactive Repeat: negative."),
    ] {
        let (status, note) = create(requested).await?;
        assert_eq!(status, StatusCode::CREATED, "{note}");
        assert_eq!(note["quotes"][0]["quoted_text"], stored);
    }
    Ok(())
}

#[tokio::test]
async fn note_quotes_validate_page_number_and_page_text() -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let a = app().await?;
    let profile_id = a.family.profile("alex");

    let mut bytes_layered = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
    bytes_layered.extend_from_slice(b"\n% layered quote validation fixture\n");
    let sha_layered =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile_id), &bytes_layered)?;
    let layered_doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
         values ($1, $2, decode($3, 'hex'), 'layered.pdf', 'application/pdf', $4, 2, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(profile_id)
    .bind(sha_layered)
    .bind(i64::try_from(bytes_layered.len())?)
    .fetch_one(&a.rt.pool)
    .await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, word_layer, text_content) \
         values ($1, 1, 595, 842, true, 'text_layer', $2), \
                ($1, 2, 595, 842, false, 'ocr', $3)",
    )
    .bind(layered_doc)
    .bind("LDL   cholesterol\nwas 142 mg/dL")
    .bind("Follow-up\t in  6 weeks")
    .execute(&a.rt.pool)
    .await?;
    let layered_src = create_src(
        &mut *a.rt.pool.acquire().await?,
        &SrcIn {
            profile_id: Some(profile_id),
            document_id: Some(layered_doc),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;

    let mut bytes_scan = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
    bytes_scan.extend_from_slice(b"\n% no-layer scan quote fixture\n");
    let sha_scan =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile_id), &bytes_scan)?;
    let scan_doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
         values ($1, $2, decode($3, 'hex'), 'scan.pdf', 'application/pdf', $4, 1, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(profile_id)
    .bind(sha_scan)
    .bind(i64::try_from(bytes_scan.len())?)
    .fetch_one(&a.rt.pool)
    .await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, word_layer, text_content) \
         values ($1, 1, 595, 842, false, 'none', null)",
    )
    .bind(scan_doc)
    .execute(&a.rt.pool)
    .await?;
    let scan_src = create_src(
        &mut *a.rt.pool.acquire().await?,
        &SrcIn {
            profile_id: Some(profile_id),
            document_id: Some(scan_doc),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;

    let (st, body) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note", "body": "Synthetic note",
            "quotes": [{"src_id": layered_src, "page_no": 3, "quoted_text": "LDL cholesterol"}]
        })),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (st, body) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note", "body": "Synthetic note",
            "quotes": [{"src_id": layered_src, "page_no": 1, "quoted_text": "Not on this page"}]
        })),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (st, body) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note", "body": "Synthetic note",
            "quotes": [{"src_id": layered_src, "page_no": 2, "quoted_text": "Wrong OCR text"}]
        })),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (st, created) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note", "body": "Synthetic note",
            "quotes": [
                {"src_id": layered_src, "page_no": 1, "quoted_text": "LDL cholesterol was 142"},
                {"src_id": layered_src, "page_no": 2, "quoted_text": "Follow-up in 6 weeks"}
            ]
        })),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    let quotes = created["quotes"].as_array().expect("quotes");
    assert_eq!(quotes.len(), 2);
    assert_eq!(quotes[0]["page_no"], 1);
    assert_eq!(quotes[0]["quoted_text"], "LDL cholesterol was 142");
    assert_eq!(quotes[1]["page_no"], 2);
    assert_eq!(quotes[1]["quoted_text"], "Follow-up in 6 weeks");
    let note_id = created["id"].as_str().expect("note id");

    let (st, body) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{note_id}/correct"),
        Some(json!({
            "kind": "note", "body": "Corrected note", "reason": "Synthetic fix",
            "quotes": [{"src_id": scan_src, "page_no": 1, "quoted_text": "Manual transcription"}]
        })),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (st, body) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{note_id}/correct"),
        Some(json!({
            "kind": "note", "body": "Corrected note", "reason": "Synthetic fix",
            "quotes": [{"src_id": layered_src, "page_no": 1, "quoted_text": "Invented line"}]
        })),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    Ok(())
}

#[tokio::test]
async fn note_date_filters_require_postgres_dates() -> R {
    let a = app().await?;
    for (date, expected) in [
        ("-5000-01-01", StatusCode::UNPROCESSABLE_ENTITY),
        ("-4713-11-23", StatusCode::UNPROCESSABLE_ENTITY),
        ("-4713-11-24", StatusCode::OK),
        ("%2B262142-12-31", StatusCode::OK),
        ("%2B262143-01-01", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        for field in ["from", "to"] {
            let uri = format!("/profiles/alex/notes?{field}={date}");
            let (status, body) = req_as(&a, "alex", Method::GET, &uri, None).await?;
            assert_eq!(status, expected, "{uri}: {body}");
        }
    }
    Ok(())
}

async fn directive_effective_dates_require_postgres_dates(correct: bool) -> R {
    let a = app().await?;
    let base = "/profiles/alex/directives";
    for (date, expected) in [
        ("-5000-01-01", StatusCode::UNPROCESSABLE_ENTITY),
        ("-4713-11-23", StatusCode::UNPROCESSABLE_ENTITY),
        ("-4713-11-24", StatusCode::CREATED),
        ("+262142-12-31", StatusCode::CREATED),
    ] {
        let uri = if correct {
            let (status, original) = req_as(
                &a,
                "alex",
                Method::POST,
                base,
                Some(json!({"title": "Original", "body": "Synthetic directive"})),
            )
            .await?;
            assert_eq!(status, StatusCode::CREATED, "{original}");
            let id = original["id"].as_str().expect("directive id");
            format!("{base}/{id}/correct")
        } else {
            base.to_owned()
        };
        let mut payload = json!({
            "title": "Updated",
            "body": "Synthetic directive",
            "effective_on": date,
        });
        if correct {
            payload["reason"] = json!("Synthetic correction");
        }
        let (status, body) = req_as(&a, "alex", Method::POST, &uri, Some(payload)).await?;
        assert_eq!(status, expected, "{uri} effective_on={date}: {body}");
        if status == StatusCode::CREATED {
            assert_eq!(body["effective_on"], date, "{body}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn directive_create_requires_postgres_dates() -> R {
    directive_effective_dates_require_postgres_dates(false).await
}

#[tokio::test]
async fn directive_correction_requires_postgres_dates() -> R {
    directive_effective_dates_require_postgres_dates(true).await
}

#[tokio::test]
async fn cycle_entry_rejects_out_of_range_date_and_allows_historical() -> R {
    let a = app().await?;

    let (st, body) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "-5000-01-01", "flow": "light"})),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (st, hist) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "1995-04-12", "flow": "medium"})),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{hist}");

    let (st, ord) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "2026-09-02", "flow": "light"})),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{ord}");
    let id = ord["id"].as_str().expect("cycle id");

    let (st, body) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/cycle/{id}/correct"),
        Some(json!({"date": "-5000-01-01", "flow": "heavy", "reason": "Synthetic correction"})),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (st, corr) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/cycle/{id}/correct"),
        Some(json!({"date": "1995-04-13", "flow": "heavy", "reason": "Synthetic backfill"})),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{corr}");

    // Cycle dates run from 0001-01-01 to 9999-12-31 (`validate_cycle_date`): every one exports and
    // imports as YYYY-MM-DD and no date arithmetic overflows. Dates just outside are refused.
    for date in ["0000-12-31", "-4713-11-24", "+10000-01-01"] {
        let (st, body) = req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/cycle",
            Some(json!({"date": date, "flow": "light"})),
        )
        .await?;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{date}: {body}");
    }
    let (st, first) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "0001-01-01", "flow": "light"})),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{first}");

    let (st, last) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle",
        Some(json!({"date": "9999-12-30", "flow": "light"})),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{last}");
    let last_id = last["id"].as_str().expect("last cycle id");

    let (st, past_end) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/cycle/{last_id}/correct"),
        Some(json!({"date": "+10000-01-01", "flow": "medium", "reason": "Synthetic correction past the end"})),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{past_end}");

    let (st, at_end) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/cycle/{last_id}/correct"),
        Some(json!({"date": "9999-12-31", "flow": "medium", "reason": "Synthetic correction to the last day"})),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{at_end}");
    Ok(())
}

#[tokio::test]
async fn http_source_hides_same_profile_lab_citation_without_read_labs() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let (_, lab_note) = quoted_note(&a, "lab_report", json!({})).await?;
    let lab_src: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
        .bind(lab_note)
        .fetch_one(&a.rt.pool)
        .await?;

    let missing = req_as(&a, "sam", Method::GET, "/sources/src_neverexisted", None).await?;
    let hidden = req_as(&a, "sam", Method::GET, &format!("/sources/{lab_src}"), None).await?;
    let hidden_text = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/sources/{lab_src}?include_text=true"),
        None,
    )
    .await?;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert_eq!(hidden, missing);
    assert_eq!(hidden_text, missing);

    let (ok_status, ok_body) = req_as(&a, "alex", Method::GET, &format!("/sources/{lab_src}"), None).await?;
    assert_eq!(ok_status, StatusCode::OK, "{ok_body}");
    Ok(())
}

#[tokio::test]
async fn clinical_record_detail_and_history_redact_hidden_successor_reason() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;

    let (st, v1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/records/condition",
        Some(json!({"text": "Synthetic baseline condition", "clinical_status": "active"})),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{v1}");
    let v1_id = v1["id"].as_str().expect("v1 id");
    let v1_src = v1["src"].as_str().expect("v1 src");

    let (st, v2) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/records/condition/{v1_id}/correct"),
        Some(json!({
            "text": "Synthetic protected condition",
            "clinical_status": "active",
            "sensitivity": ["mental_health"],
            "reason": "Synthetic protected diagnosis update"
        })),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{v2}");

    // Caregiver with read:records only (no read:sensitive): source, v1 detail, and ?history=true all omit the reason.
    let (st, src_body) = req_as(&a, "sam", Method::GET, &format!("/sources/{v1_src}"), None).await?;
    assert_eq!(st, StatusCode::OK, "{src_body}");
    assert!(src_body["facts"][0]["status_reason"].is_null(), "{src_body}");

    let (st, detail) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/records/condition/{v1_id}"),
        None,
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "{detail}");
    assert_eq!(detail["status"], "superseded", "{detail}");
    assert!(
        detail["status_reason"].is_null(),
        "v1 detail leaked hidden successor reason: {detail}"
    );

    let (st, hist) = req_as(
        &a,
        "sam",
        Method::GET,
        "/profiles/alex/records/condition?history=true",
        None,
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "{hist}");
    let items = hist["items"].as_array().expect("items");
    let v1_item = items.iter().find(|i| i["id"] == v1_id).expect("v1 in history");
    assert!(
        v1_item["status_reason"].is_null(),
        "history leaked hidden successor reason: {v1_item}"
    );

    // Owner still sees the reason in detail and history.
    let (st, owner_detail) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/records/condition/{v1_id}"),
        None,
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "{owner_detail}");
    assert_eq!(owner_detail["status_reason"], "Synthetic protected diagnosis update");

    let (st, owner_hist) = req_as(
        &a,
        "alex",
        Method::GET,
        "/profiles/alex/records/condition?history=true",
        None,
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "{owner_hist}");
    let owner_v1 = owner_hist["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|i| i["id"] == v1_id)
        .expect("v1 in owner history");
    assert_eq!(owner_v1["status_reason"], "Synthetic protected diagnosis update");
    Ok(())
}

#[tokio::test]
async fn read_summary_only_cannot_read_private_note_source_but_keeps_legacy_notes() -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let a = app().await?;
    let mut c = a.rt.pool.acquire().await?;
    sqlx::query(
        "insert into profile_grant (user_id, profile_id, role, categories) \
         values ($1, $2, 'caregiver', array['read:summary']) \
         on conflict (user_id, profile_id) do update \
         set role = 'caregiver', categories = array['read:summary']",
    )
    .bind(a.family.user("sam"))
    .bind(a.family.profile("alex"))
    .execute(&mut *c)
    .await?;

    let (st, n1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Synthetic private note v1"})),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{n1}");
    let n1_id = n1["id"].as_str().expect("n1 id");
    let n1_src = n1["src"].as_str().expect("n1 src");

    let (st, n2) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{n1_id}/correct"),
        Some(json!({
            "kind": "note",
            "body": "Synthetic private note v2",
            "reason": "Synthetic private note correction"
        })),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{n2}");

    // Seed a legacy priorities note on Alex.
    let legacy_src = create_src(
        &mut c,
        &SrcIn {
            profile_id: Some(a.family.profile("alex")),
            ..SrcIn::manual(Some(a.family.user("alex")))
        },
    )
    .await?;
    let legacy_id: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, body, author_kind, author_id, src_id) \
         values ($1, 'priorities', 'Synthetic legacy priority', 'person', $2, $3) returning id",
    )
    .bind(a.family.profile("alex"))
    .bind(a.family.user("alex"))
    .bind(&legacy_src)
    .fetch_one(&mut *c)
    .await?;
    drop(c);

    // Sam can read legacy notes with read:summary. The private note is hidden.
    let (st, _) = req_as(&a, "sam", Method::GET, &format!("/profiles/alex/notes/{n1_id}"), None).await?;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, legacy) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes/{legacy_id}"),
        None,
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "{legacy}");
    assert_eq!(legacy["body"], "Synthetic legacy priority");

    let missing = req_as(&a, "sam", Method::GET, "/sources/src_neverexisted", None).await?;
    let hidden = req_as(&a, "sam", Method::GET, &format!("/sources/{n1_src}"), None).await?;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert_eq!(hidden, missing, "read:summary leaked private note source: {hidden:?}");

    // Legacy note source remains readable with read:summary.
    let (st, legacy_body) = req_as(&a, "sam", Method::GET, &format!("/sources/{legacy_src}"), None).await?;
    assert_eq!(st, StatusCode::OK, "{legacy_body}");
    Ok(())
}

async fn source_redacts_sensitive_care_plan_correction(path: &str, table: &str, original: Value) -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let base = format!("/profiles/alex/{path}");
    let (status, v1) = req_as(&a, "alex", Method::POST, &base, Some(original.clone())).await?;
    assert_eq!(status, StatusCode::CREATED, "{v1}");
    let id = v1["id"].as_str().expect("original id");
    let src = v1["src"].as_str().expect("original source");
    let reason = "Synthetic sensitive correction";
    let mut correction = original;
    correction["sensitivity"] = json!(["mental_health"]);
    correction["reason"] = json!(reason);
    let (status, v2) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("{base}/{id}/correct"),
        Some(correction),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{v2}");

    let source_uri = format!("/sources/{src}");
    for (reader, expected) in [("sam", Value::Null), ("alex", json!(reason))] {
        let (status, body) = req_as(&a, reader, Method::GET, &source_uri, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let fact = &body["facts"][0];
        assert_eq!(fact["table"], table, "{body}");
        assert_eq!(fact["id"], id, "{body}");
        assert_eq!(fact["status"], "superseded", "{body}");
        assert_eq!(fact.get("status_reason"), Some(&expected), "{reader}: {body}");
    }
    Ok(())
}

#[tokio::test]
async fn http_source_redacts_sensitive_appointment_correction() -> R {
    source_redacts_sensitive_care_plan_correction(
        "appointments",
        "appointment",
        json!({"title": "Synthetic appointment", "starts_at": "2027-02-12T10:30:00Z"}),
    )
    .await
}

#[tokio::test]
async fn http_source_redacts_sensitive_supplement_plan_correction() -> R {
    source_redacts_sensitive_care_plan_correction(
        "supplement-plans",
        "supplement_plan",
        json!({"name": "Synthetic supplement", "decision": "planned"}),
    )
    .await
}

#[tokio::test]
async fn http_source_keeps_superseded_reason_without_successor_row() -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut c = a.rt.pool.acquire().await?;

    let ds_src = create_src(
        &mut c,
        &SrcIn {
            profile_id: Some(alex),
            import_ref: Some("synthetic-genome-v1.json".into()),
            ..SrcIn::new("genome_facts")
        },
    )
    .await?;
    let finding_src = create_src(
        &mut c,
        &SrcIn {
            profile_id: Some(alex),
            import_ref: Some("synthetic-genome-v1.json".into()),
            ..SrcIn::new("genome_facts")
        },
    )
    .await?;
    let ds_id: Uuid = sqlx::query_scalar(
        "insert into genome_dataset (profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob, build, owngenome_version, db_versions, src_id, status, status_reason) \
         values ($1, 'SYNTH-SAMPLE-1', 'wgs', '1.0', decode('0001', 'hex'), decode('0001', 'hex'), 'GRCh38', '0.1.0', '{}'::jsonb, $2, 'superseded', 'a newer facts file for this sample') returning id",
    )
    .bind(alex)
    .bind(&ds_src)
    .fetch_one(&mut *c)
    .await?;
    sqlx::query(
        "insert into genome_finding (profile_id, dataset_id, fact_id, category, gene, evidence, confidence, sensitive, adult_onset, status, status_reason, src_id, fact) \
         values ($1, $2, 'f_0123456789abcdef', 'pgx', 'CYP2C19', 'E1', 'high', false, false, 'superseded', 're-run', $3, '{}'::jsonb)",
    )
    .bind(alex)
    .bind(ds_id)
    .bind(&finding_src)
    .execute(&mut *c)
    .await?;
    drop(c);

    let (st, body) = req_as(&a, "alex", Method::GET, &format!("/sources/{finding_src}"), None).await?;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["facts"][0]["status"], "superseded", "{body}");
    assert_eq!(
        body["facts"][0]["status_reason"], "re-run",
        "HTTP dropped supersession reason when there is no successor row: {body}"
    );
    Ok(())
}

#[tokio::test]
async fn note_quotes_require_page_evidence_on_create_and_correct() -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let mut bytes = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
    bytes.extend_from_slice(b"\n% unparsed null-pages fixture\n");
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile_id), &bytes)?;
    let doc_id: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
         values ($1, $2, decode($3, 'hex'), 'unparsed.pdf', 'application/pdf', $4, null, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(profile_id)
    .bind(sha)
    .bind(i64::try_from(bytes.len())?)
    .fetch_one(&a.rt.pool)
    .await?;
    let src_id = create_src(
        &mut *a.rt.pool.acquire().await?,
        &SrcIn {
            profile_id: Some(profile_id),
            document_id: Some(doc_id),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;

    // Page 999 cannot be checked when document.pages is NULL and no document_page rows exist.
    let (st, body) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Synthetic note",
            "quotes": [{"src_id": src_id, "page_no": 999, "quoted_text": "Unverifiable page"}]
        })),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (st, created) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Synthetic note without quote"})),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    let note_id = created["id"].as_str().expect("note id");

    let (st, body) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{note_id}/correct"),
        Some(json!({
            "kind": "note",
            "body": "Corrected note",
            "reason": "Synthetic fix",
            "quotes": [{"src_id": src_id, "page_no": 999, "quoted_text": "Unverifiable page"}]
        })),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    Ok(())
}

#[tokio::test]
async fn clinical_detail_and_history_redact_moved_successor_reason() -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let sam = a.family.profile("sam");
    let mut c = a.rt.pool.acquire().await?;

    let mut doc_ids = Vec::new();
    let mut src_ids = Vec::new();
    for idx in 0..2u8 {
        let mut bytes = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
        bytes.extend_from_slice(format!("\n%synthetic-fhir-bundle-{idx}\n").as_bytes());
        let sha =
            a.rt.blobs
                .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), &bytes)?;
        let doc_id: Uuid = sqlx::query_scalar(
            "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
             values ($1, $2, decode($3, 'hex'), $4, 'application/pdf', $5, 1, 'other', 'active') returning id",
        )
        .bind(a.family.household_id)
        .bind(alex)
        .bind(sha)
        .bind(format!("bundle-v{idx}.json"))
        .bind(i64::try_from(bytes.len())?)
        .fetch_one(&mut *c)
        .await?;
        let src_id = create_src(
            &mut c,
            &SrcIn {
                profile_id: Some(alex),
                document_id: Some(doc_id),
                import_ref: Some(format!("Condition/synth-cond-v{idx}")),
                ..SrcIn::new("fhir_import")
            },
        )
        .await?;
        doc_ids.push(doc_id);
        src_ids.push(src_id);
    }

    let v1_id: Uuid = sqlx::query_scalar(
        "insert into condition (profile_id, text, clinical_status, verification_status, src_id, status, status_reason, fhir) \
         values ($1, 'Synthetic Asthma', 'active', 'confirmed', $2, 'superseded', 'Updated by v2 FHIR bundle', '{}'::jsonb) returning id",
    )
    .bind(alex)
    .bind(&src_ids[0])
    .fetch_one(&mut *c)
    .await?;
    sqlx::query(
        "insert into condition (profile_id, text, clinical_status, verification_status, src_id, status, supersedes, fhir) \
         values ($1, 'Synthetic Asthma', 'resolved', 'confirmed', $2, 'current', $3, '{}'::jsonb)",
    )
    .bind(alex)
    .bind(&src_ids[1])
    .bind(v1_id)
    .execute(&mut *c)
    .await?;

    // Move v2 bundle document from Alex to Sam.
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(sam)
        .bind(doc_ids[1])
        .execute(&mut *c)
        .await?;
    drop(c);

    // /sources already redacts v1's status_reason when v2's citation document moved.
    let (st, src_body) = req_as(&a, "alex", Method::GET, &format!("/sources/{}", src_ids[0]), None).await?;
    assert_eq!(st, StatusCode::OK, "{src_body}");
    assert!(
        src_body["facts"][0]["status_reason"].is_null(),
        "expected /sources to redact status_reason: {src_body}"
    );

    // Clinical detail must match /sources and redact v1's status_reason.
    let (st, detail) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/records/condition/{v1_id}"),
        None,
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "{detail}");
    assert!(
        detail["status_reason"].is_null(),
        "clinical detail leaked moved successor status_reason: {detail}"
    );

    // Clinical history must also redact v1's status_reason.
    let (st, hist) = req_as(
        &a,
        "alex",
        Method::GET,
        "/profiles/alex/records/condition?history=true",
        None,
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "{hist}");
    let v1_row = hist["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["id"] == json!(v1_id.to_string()))
        .expect("v1 in history");
    assert!(
        v1_row["status_reason"].is_null(),
        "clinical history leaked moved successor status_reason: {v1_row}"
    );
    Ok(())
}

#[tokio::test]
async fn legacy_note_operations_require_summary_scope() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let profile = a.family.profile("alex");
    let sam = a.family.user("sam");
    sqlx::query("update profile_grant set categories = array['read:records', 'write:propose'] where profile_id = $1 and user_id = $2")
        .bind(profile)
        .bind(sam)
        .execute(&a.rt.pool)
        .await?;
    let notes_path = "/profiles/alex/notes";
    let (status, private) = req_as(
        &a,
        "alex",
        Method::POST,
        notes_path,
        Some(json!({
            "kind": "note", "body": "Synthetic record note"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{private}");

    // One of each kind, since all three predate the private records API.
    let mut legacy_ids = Vec::new();
    for kind in ownhealth_core::notes::LEGACY_NOTE_KINDS {
        let id: Uuid = sqlx::query_scalar(
            "insert into note (profile_id, kind, body, author_kind, author_id) \
             values ($1, $2, 'Synthetic legacy note', 'person', $3) returning id",
        )
        .bind(profile)
        .bind(kind)
        .bind(a.family.user("alex"))
        .fetch_one(&a.rt.pool)
        .await?;
        legacy_ids.push((kind, id));
    }

    let (status, list) = req_as(&a, "sam", Method::GET, notes_path, None).await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().expect("items").len(), 1, "{list}");
    assert_eq!(list["items"][0]["id"], private["id"], "{list}");
    for (kind, id) in &legacy_ids {
        let filtered = format!("{notes_path}?kind={kind}");
        let (status, list) = req_as(&a, "sam", Method::GET, &filtered, None).await?;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["items"], json!([]), "{list}");
        let detail = format!("{notes_path}/{id}");
        let (status, body) = req_as(&a, "sam", Method::GET, &detail, None).await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("{detail}/correct"),
            Some(json!({"kind": kind, "body": "New text", "reason": "Corrected"})),
        )
        .await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("{detail}/retract"),
            Some(json!({"reason": "Duplicate"})),
        )
        .await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("update profile_grant set categories = array['read:summary', 'write:propose'] where profile_id = $1 and user_id = $2")
        .bind(profile)
        .bind(sam)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let (status, list) = req_as(&a, "sam", Method::GET, notes_path, None).await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().expect("items").len(), 3, "{list}");
    for (kind, id) in legacy_ids {
        let detail = format!("{notes_path}/{id}");
        let (status, body) = req_as(&a, "sam", Method::GET, &detail, None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["body"], "Synthetic legacy note");
        let (status, corrected) = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("{detail}/correct"),
            Some(json!({"kind": kind, "body": "New text", "reason": "Corrected"})),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{corrected}");
        let corrected_id = corrected["id"].as_str().expect("corrected id");
        let (status, body) = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("{notes_path}/{corrected_id}/retract"),
            Some(json!({"reason": "Duplicate"})),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    Ok(())
}

#[tokio::test]
async fn bounded_quotes_must_match_visible_words_inside_the_box() -> R {
    use ownhealth_core::blobs::{BlobOwner, sha256_hex_to_bytes};

    let a = app().await?;
    let (doc_id, note_id) = quoted_note(&a, "other", json!({})).await?;
    let src_id: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
        .bind(note_id)
        .fetch_one(&a.rt.pool)
        .await?;
    let words = json!({"words": [
        {"text": "Different", "x0": 11, "top": 11, "x1": 55, "bottom": 19},
        {"text": "region", "x0": 60, "top": 11, "x1": 85, "bottom": 19},
        {"text": "Synthetic", "x0": 11, "top": 41, "x1": 55, "bottom": 49},
        {"text": "excerpt.", "x0": 60, "top": 40, "x1": 85, "bottom": 50},
        {"text": "(142)", "x0": 11, "top": 61, "x1": 33, "bottom": 69},
        {"text": "Hb:", "x0": 11, "top": 81, "x1": 33, "bottom": 89},
        {"text": "142*", "x0": 38, "top": 81, "x1": 62, "bottom": 89},
        {"text": "mg/dL,", "x0": 67, "top": 81, "x1": 97, "bottom": 89},
        {"text": "142", "x0": 11, "top": 101, "x1": 33, "bottom": 109},
        {"text": "-142", "x0": 11, "top": 121, "x1": 33, "bottom": 129},
        {"text": "„Hb", "x0": 11, "top": 141, "x1": 33, "bottom": 149},
        {"text": "‹Hb›…", "x0": 11, "top": 161, "x1": 40, "bottom": 169},
        {"text": "Hb", "x0": 11, "top": 181, "x1": 33, "bottom": 189},
        {"text": "142", "x0": 38, "top": 181, "x1": 62, "bottom": 189},
        {"text": "4.1–5.0", "x0": 11, "top": 201, "x1": 65, "bottom": 209},
        {"text": "Invisible", "x0": 70, "top": 51, "x1": 95, "bottom": 59, "hidden": "tiny"}
    ]});
    let hash = a.rt.blobs.put_bytes(
        BlobOwner::Profile(a.family.profile("alex")),
        &serde_json::to_vec(&words)?,
    )?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, words_blob, text_content) \
         values ($1, 1, 595, 842, true, $2, 'Different region Synthetic excerpt. Invisible') \
         on conflict (document_id, page_no) do update \
         set words_blob = excluded.words_blob, text_content = excluded.text_content",
    )
    .bind(doc_id)
    .bind(sha256_hex_to_bytes(&hash)?)
    .execute(&a.rt.pool)
    .await?;
    let path = || format!("/profiles/alex/notes/{note_id}/correct");
    let payload = |bbox: [i32; 4], quoted_text: &str| {
        json!({
            "kind": "note", "body": "Synthetic note", "reason": "Corrected quote",
            "quotes": [{"src_id": src_id, "page_no": 1, "bbox": bbox, "quoted_text": quoted_text, "clipped": quoted_text != "excerpt."}]
        })
    };
    for (bbox, quote) in [
        ([10, 10, 90, 20], "Synthetic excerpt."),
        ([10, 39, 80, 60], "Synthetic excerpt."),
        ([10, 39, 100, 60], "Invisible"),
        ([10, 60, 35, 70], "42"),
        ([10, 80, 99, 90], "Hb 142 mg/dL"),
        ([10, 100, 35, 110], "42"),
        ([10, 120, 35, 130], "142"),
        ([10, 200, 70, 210], "4.1"),
    ] {
        // Creation accepts the same quote shape, without a correction reason.
        let mut create = payload(bbox, quote);
        create.as_object_mut().expect("object").shift_remove("reason");
        let (status, body) = req_as(&a, "alex", Method::POST, "/profiles/alex/notes", Some(create)).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains("inside the cited bbox"), "{body}");
        let (status, body) = req_as(&a, "alex", Method::POST, &path(), Some(payload(bbox, quote))).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    for (bbox, requested, stored) in [
        ([10, 60, 35, 70], "142", "(142)"),
        ([10, 80, 35, 90], "Hb", "Hb:"),
        ([37, 80, 64, 90], "142", "142*"),
        ([66, 80, 99, 90], "mg/dL", "mg/dL,"),
        ([10, 80, 99, 90], "Hb 142* mg/dL", "Hb: 142* mg/dL,"),
        ([10, 140, 35, 150], "Hb", "„Hb"),
        ([10, 160, 42, 170], "Hb", "‹Hb›…"),
        ([10, 180, 65, 190], "Hb 142.", "Hb 142"),
        ([10, 180, 65, 190], "„Hb 142…", "Hb 142"),
    ] {
        let mut create = payload(bbox, requested);
        create.as_object_mut().expect("object").shift_remove("reason");
        let (status, body) = req_as(&a, "alex", Method::POST, "/profiles/alex/notes", Some(create)).await?;
        assert_eq!(status, StatusCode::CREATED, "{requested}: {body}");
        assert_eq!(body["quotes"][0]["quoted_text"], stored);
        assert_eq!(body["quotes"][0]["clipped"], false);
    }
    let bbox = [10, 39, 90, 51];
    let mut create = payload(bbox, "excerpt.");
    create.as_object_mut().expect("object").shift_remove("reason");
    let (status, body) = req_as(&a, "alex", Method::POST, "/profiles/alex/notes", Some(create)).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["quotes"][0]["quoted_text"], "excerpt.");
    assert_eq!(body["quotes"][0]["clipped"], true);
    let (status, body) = req_as(
        &a,
        "alex",
        Method::POST,
        &path(),
        Some(payload(bbox, "Synthetic   excerpt.")),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["quotes"][0]["quoted_text"], "Synthetic excerpt.");
    assert_eq!(body["quotes"][0]["clipped"], false);
    assert_eq!(body["quotes"][0]["bbox"], json!([10.0, 39.0, 90.0, 51.0]));
    Ok(())
}

#[tokio::test]
async fn bounded_ocr_quote_accepts_the_rounded_source_box() -> R {
    use ownhealth_core::blobs::{BlobOwner, sha256_hex_to_bytes};

    let a = app().await?;
    let (doc_id, note_id) = quoted_note(&a, "other", json!({})).await?;
    let (src_id, bbox): (String, Vec<f32>) = sqlx::query_as(
        "update src set bbox = array[72.13, 104.22, 93.46, 114.58]::real[] \
         where id = (select src_id from note_quote where note_id = $1) returning id, bbox",
    )
    .bind(note_id)
    .fetch_one(&a.rt.pool)
    .await?;
    let words = json!({"words": [
        {"text": "14,2", "x0": 72.126, "top": 104.216, "x1": 93.464, "bottom": 114.584},
        {"text": "23,5", "x0": 98.125, "top": 104.216, "x1": 119.464, "bottom": 114.584}
    ]});
    let hash = a.rt.blobs.put_bytes(
        BlobOwner::Profile(a.family.profile("alex")),
        &serde_json::to_vec(&words)?,
    )?;
    sqlx::query(
        "insert into document_page \
         (document_id, page_no, width_pt, height_pt, text_layer_ok, word_layer, words_blob, text_content) \
         values ($1, 1, 595, 842, false, 'ocr', $2, '14,2 23,5') \
         on conflict (document_id, page_no) do update \
         set words_blob = excluded.words_blob, text_content = excluded.text_content, \
             word_layer = excluded.word_layer, text_layer_ok = excluded.text_layer_ok",
    )
    .bind(doc_id)
    .bind(sha256_hex_to_bytes(&hash)?)
    .execute(&a.rt.pool)
    .await?;

    let payload = |text: &str| {
        json!({
            "kind": "note", "body": "Synthetic note",
            "quotes": [{"src_id": src_id, "page_no": 1, "bbox": bbox, "origin": "ocr_text", "quoted_text": text}]
        })
    };
    let path = "/profiles/alex/notes";
    let (status, body) = req_as(&a, "alex", Method::POST, path, Some(payload("14,2"))).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["quotes"][0]["quoted_text"], "14,2");
    let (status, body) = req_as(&a, "alex", Method::POST, path, Some(payload("23,5"))).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("inside the cited bbox"), "{body}");
    Ok(())
}

#[tokio::test]
async fn clinical_history_batches_successor_visibility() -> R {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sqlx::ConnectOptions;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use tracing::instrument::WithSubscriber;
    use tracing::metadata::LevelFilter;
    use tracing_subscriber::layer::{Context, SubscriberExt};

    struct CountQueries(Arc<AtomicUsize>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CountQueries {
        fn max_level_hint(&self) -> Option<LevelFilter> {
            Some(LevelFilter::WARN)
        }

        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            if event.metadata().target() == "sqlx::query" {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    let mut a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let (moved_doc, _) = quoted_note(&a, "other", json!({})).await?;
    let alex = a.family.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(a.family.profile("sam"))
        .bind(moved_doc)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "insert into src (id, profile_id, kind, document_id, page_no, actor_kind) \
         select 'src_history_' || n, $1, 'manual', null::uuid, null::int, 'user' from generate_series(1, 100) n \
         union all \
         select 'src_successor_' || n, $1, \
           case when n % 3 = 0 then 'document_region' else 'manual' end, \
           case when n % 3 = 0 then $2 end, case when n % 3 = 0 then 1 end, 'user' \
         from generate_series(1, 100) n",
    )
    .bind(alex)
    .bind(moved_doc)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into condition (profile_id, text, src_id, fhir, status, status_reason, superseded_at) \
         select $1, 'Baseline ' || n, 'src_history_' || n, '{}'::jsonb, 'superseded', 'Corrected ' || n, now() \
         from generate_series(1, 100) n",
    )
    .bind(alex)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into condition (profile_id, text, src_id, fhir, supersedes, sensitivity) \
         select $1, 'Successor ' || n, 'src_successor_' || n, '{}'::jsonb, p.id, \
           case when n % 3 = 1 then array['mental_health'] else '{}'::text[] end \
         from generate_series(1, 100) n join condition p on p.src_id = 'src_history_' || n",
    )
    .bind(alex)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // Emit SQLx statement events at the level the test subscriber enables.
    let options = a._db.url.parse::<PgConnectOptions>()?.log_statements("warn".parse()?);
    a.rt.pool = PgPoolOptions::new().connect_with(options).await?;
    let queries = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(CountQueries(queries.clone()));
    let (status, history) = req_as(
        &a,
        "sam",
        Method::GET,
        "/profiles/alex/records/condition?history=true",
        None,
    )
    .with_subscriber(subscriber)
    .await?;
    assert_eq!(status, StatusCode::OK, "{history}");
    let count = queries.load(Ordering::Relaxed);
    assert!((1..85).contains(&count), "history ran {count} SQL statements");
    let items = history["items"].as_array().expect("items");
    for n in 1..=100 {
        let src = format!("src_history_{n}");
        let row = items.iter().find(|item| item["src"] == src).expect("history row");
        let reason = if n % 3 == 2 {
            json!(format!("Corrected {n}"))
        } else {
            Value::Null
        };
        assert_eq!(row["status_reason"], reason, "{row}");
    }
    Ok(())
}

#[tokio::test]
async fn note_quote_locks_its_document_until_the_note_commits() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::notes::{NoteIn, add_note};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let (doc_id, note_id) = quoted_note(&a, "other", json!({})).await?;
    let src_id: String = sqlx::query_scalar("select src_id from note_quote where note_id = $1")
        .bind(note_id)
        .fetch_one(&a.rt.pool)
        .await?;
    let profile_id = a.family.profile("alex");
    let user_id = a.family.user("alex");
    let principal = Principal::session(user_id, a.family.household_id);
    let input: NoteIn = serde_json::from_value(json!({
        "profile_id": profile_id, "kind": "note", "body": "Synthetic note with evidence",
        "quotes": [{"src_id": src_id, "page_no": 1, "quoted_text": "Synthetic excerpt."}]
    }))?;
    let src = SrcRef::New(SrcIn::manual(Some(user_id)));
    let mut writer = a.rt.pool.begin().await?;
    let perm = effective_permission(&mut writer, &principal, profile_id).await?;
    let saved = add_note(
        &mut writer,
        &a.rt.blobs,
        &perm,
        &ownhealth_core::testing::OpensEverySource,
        &input,
        &src,
        None,
        true,
    )
    .await?;
    assert_eq!(saved.quotes.len(), 1);

    // FOR NO KEY UPDATE conflicts with the resolver's share lock, but not with the foreign key's
    // key-share lock. A second transaction must be able to acquire it as soon as the note commits.
    let update_lock = "select id from document where id = $1 for no key update nowait";
    let result = sqlx::query_scalar::<_, Uuid>(update_lock)
        .bind(doc_id)
        .fetch_one(&a.rt.pool)
        .await;
    assert!(
        matches!(&result, Err(sqlx::Error::Database(err)) if err.code().as_deref() == Some("55P03")),
        "the quote transaction must hold the document: {result:?}"
    );
    writer.commit().await?;
    let unlocked: Uuid = sqlx::query_scalar(update_lock)
        .bind(doc_id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(unlocked, doc_id);
    Ok(())
}

#[tokio::test]
async fn cr287_source_checks_every_successor_before_showing_the_reason() -> R {
    use ownhealth_core::care_plans::{AppointmentIn, CarePlanOptions, add_appointment};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let root = "/profiles/alex/appointments";
    let draft = json!({"title": "Synthetic appointment", "starts_at": "2027-02-12T10:30:00Z"});
    let (status, original) = req_as(&a, "alex", Method::POST, root, Some(draft.clone())).await?;
    assert_eq!(status, StatusCode::CREATED, "{original}");
    let id: Uuid = serde_json::from_value(original["id"].clone())?;
    let src = original["src"].as_str().expect("appointment source");
    let mut correction = draft.clone();
    correction["reason"] = json!("Synthetic change");
    correction["sensitivity"] = json!(["mental_health"]);
    let (status, hidden) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("{root}/{id}/correct"),
        Some(correction),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{hidden}");

    // Stored branches can contain a second, independently written successor.
    let mut visible = draft;
    visible["profile_id"] = json!(a.family.profile("alex"));
    let input: AppointmentIn = serde_json::from_value(visible)?;
    let mut opts = CarePlanOptions::new("person", true);
    opts.supersedes = Some(id);
    let other = add_appointment(
        &mut *a.rt.pool.acquire().await?,
        &input,
        &SrcRef::New(SrcIn::manual(Some(a.family.user("alex")))),
        opts,
    )
    .await?;
    // A journal shares the second successor's source, so it requires read:summary.
    sqlx::query(
        "insert into note (profile_id, kind, author_kind, body, src_id) values ($1, 'journal', 'person', $2, $3)",
    )
    .bind(a.family.profile("alex"))
    .bind("Synthetic journal")
    .bind(&other.src_id)
    .execute(&a.rt.pool)
    .await?;

    let uri = format!("/sources/{src}");
    let (status, owner) = req_as(&a, "alex", Method::GET, &uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{owner}");
    assert_eq!(owner["facts"][0]["status_reason"], "Synthetic change");
    // Each grant hides a different successor. Keeping either row alone exposes the reason
    // to one of these readers, regardless of which row the database returns last.
    let hidden_src = hidden["src"].as_str().expect("sensitive appointment source");
    let mut reasons = Vec::new();
    for (extra, shown_src) in [("read:summary", other.src_id.as_str()), ("read:sensitive", hidden_src)] {
        sqlx::query(
            "update profile_grant set categories = array['read:records', $3]
             where user_id = $1 and profile_id = $2",
        )
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(extra)
        .execute(&a.rt.pool)
        .await?;
        let (status, shown) = req_as(&a, "sam", Method::GET, &format!("/sources/{shown_src}"), None).await?;
        assert_eq!(status, StatusCode::OK, "{shown}");
        let (status, reader) = req_as(&a, "sam", Method::GET, &uri, None).await?;
        assert_eq!(status, StatusCode::OK, "{reader}");
        reasons.push(reader["facts"][0].get("status_reason").cloned());
    }
    assert_eq!(reasons, [Some(Value::Null), Some(Value::Null)]);
    Ok(())
}

#[tokio::test]
async fn cr287_notes_reject_quotes_on_a_document_without_stored_pages() -> R {
    let a = app().await?;
    let (doc, _) = quoted_note(&a, "other", json!({})).await?;
    let src: String = sqlx::query_scalar("select src_id from note_quote where document_id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    sqlx::query("delete from document_page where document_id = $1")
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
    let (status, body) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(quote_payload(&src)),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("cannot be verified"), "{body}");
    Ok(())
}

#[tokio::test]
async fn cr287_notes_limit_the_resolved_text_of_each_quote_and_all_quotes() -> R {
    use ownhealth_core::blobs::{BlobOwner, sha256_hex_to_bytes};

    let a = app().await?;
    let (doc, _) = quoted_note(&a, "other", json!({})).await?;
    let src: String = sqlx::query_scalar("select src_id from note_quote where document_id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    let long = "x".repeat(2000);
    let medium = "y".repeat(1999);
    let words = json!({"words": [
        {"text": format!("“{long}"), "x0": 11, "top": 11, "x1": 33, "bottom": 19},
        {"text": format!("“{medium}"), "x0": 11, "top": 41, "x1": 33, "bottom": 49},
        {"text": "zz", "x0": 11, "top": 81, "x1": 33, "bottom": 89}
    ]});
    let hash = a.rt.blobs.put_bytes(
        BlobOwner::Profile(a.family.profile("alex")),
        &serde_json::to_vec(&words)?,
    )?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, words_blob) \
         values ($1, 1, 595, 842, true, $2) on conflict (document_id, page_no) do update \
         set words_blob = excluded.words_blob, text_layer_ok = true, word_layer = 'text_layer'",
    )
    .bind(doc)
    .bind(sha256_hex_to_bytes(&hash)?)
    .execute(&a.rt.pool)
    .await?;

    let quote = |quoted_text: &str, top: i32| {
        json!({
            "src_id": src, "page_no": 1, "bbox": [10, top, 34, top + 10], "quoted_text": quoted_text
        })
    };
    let mut observed = Vec::new();
    for (quotes, error) in [
        (vec![quote(&long, 10)], "each quote"),
        (
            vec![quote(&medium, 40), quote(&medium, 40), quote("zz", 80)],
            "total quote text",
        ),
        (vec![quote(&medium, 40), quote(&medium, 40)], ""),
    ] {
        let (status, body) = req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({
                "kind": "note", "body": "Synthetic note", "quotes": quotes
            })),
        )
        .await?;
        let expected_text = if error.is_empty() {
            body["quotes"][0]["quoted_text"] == format!("“{medium}")
        } else {
            body["detail"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(error))
        };
        observed.push((status, expected_text));
    }
    assert_eq!(
        observed,
        [
            (StatusCode::UNPROCESSABLE_ENTITY, true),
            (StatusCode::UNPROCESSABLE_ENTITY, true),
            (StatusCode::CREATED, true),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn cr287_notes_reject_quotes_without_verifiable_page_text() -> R {
    let a = app().await?;
    let (doc, _) = quoted_note(&a, "other", json!({})).await?;
    let src: String = sqlx::query_scalar("select src_id from note_quote where document_id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    let mut results = Vec::new();
    for (layer, text_ok, text) in [("none", false, Some("Synthetic excerpt.")), ("text_layer", true, None)] {
        sqlx::query(
            "update document_page set word_layer = $2, text_layer_ok = $3, text_content = $4
             where document_id = $1 and page_no = 1",
        )
        .bind(doc)
        .bind(layer)
        .bind(text_ok)
        .bind(text)
        .execute(&a.rt.pool)
        .await?;
        results.push(
            req_as(
                &a,
                "alex",
                Method::POST,
                "/profiles/alex/notes",
                Some(quote_payload(&src)),
            )
            .await?,
        );
    }
    for (status, body) in results {
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains("cannot be verified"), "{body}");
    }
    Ok(())
}

#[tokio::test]
async fn page_only_note_quotes_compute_clipped_and_enforce_rules() -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let sam = a.family.profile("sam");

    // Seed a 2-page document for Alex: page 1 has a PDF text layer, page 2 has an OCR layer.
    let mut bytes = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
    bytes.extend_from_slice(b"\n% page-only quote clipping fixture\n");
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), &bytes)?;
    let doc_id: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
         values ($1, $2, decode($3, 'hex'), 'page-only.pdf', 'application/pdf', $4, 2, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .bind(sha)
    .bind(i64::try_from(bytes.len())?)
    .fetch_one(&a.rt.pool)
    .await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, word_layer, text_content) \
         values ($1, 1, 595, 842, true, 'text_layer', $2), \
                ($1, 2, 595, 842, false, 'ocr', $3)",
    )
    .bind(doc_id)
    .bind("Synthetic reading: 142 mg/dL")
    .bind("Follow-up in 6 weeks")
    .execute(&a.rt.pool)
    .await?;
    let src_id = create_src(
        &mut *a.rt.pool.acquire().await?,
        &SrcIn {
            profile_id: Some(alex),
            document_id: Some(doc_id),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;

    // Seed a scanned page without a text or OCR layer.
    let mut scan_bytes = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
    scan_bytes.extend_from_slice(b"\n% page-only scan fixture\n");
    let scan_sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), &scan_bytes)?;
    let scan_doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
         values ($1, $2, decode($3, 'hex'), 'page-only-scan.pdf', 'application/pdf', $4, 1, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .bind(scan_sha)
    .bind(i64::try_from(scan_bytes.len())?)
    .fetch_one(&a.rt.pool)
    .await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, word_layer, text_content) \
         values ($1, 1, 595, 842, false, 'none', null)",
    )
    .bind(scan_doc)
    .execute(&a.rt.pool)
    .await?;
    let scan_src = create_src(
        &mut *a.rt.pool.acquire().await?,
        &SrcIn {
            profile_id: Some(alex),
            document_id: Some(scan_doc),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;

    // Seed a document belonging to Sam (not visible on Alex's profile).
    let mut other_bytes = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
    other_bytes.extend_from_slice(b"\n% sam hidden doc fixture\n");
    let other_sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(sam), &other_bytes)?;
    let other_doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
         values ($1, $2, decode($3, 'hex'), 'sam-doc.pdf', 'application/pdf', $4, 1, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(sam)
    .bind(other_sha)
    .bind(i64::try_from(other_bytes.len())?)
    .fetch_one(&a.rt.pool)
    .await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, word_layer, text_content) \
         values ($1, 1, 595, 842, true, 'text_layer', 'Private Sam excerpt')",
    )
    .bind(other_doc)
    .execute(&a.rt.pool)
    .await?;
    let sam_src = create_src(
        &mut *a.rt.pool.acquire().await?,
        &SrcIn {
            profile_id: Some(sam),
            document_id: Some(other_doc),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;

    // Seed a base note so we can exercise both create and correction paths.
    let (st, base) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Initial note"})),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{base}");
    let mut current_note_id = base["id"].as_str().expect("note id").to_string();

    // 1. Substring inside a word ("42" in "142") is rejected on both create and correct.
    for is_correct in [false, true] {
        let (uri, payload) = if is_correct {
            (
                format!("/profiles/alex/notes/{current_note_id}/correct"),
                json!({
                    "kind": "note", "body": "Corrected", "reason": "Test substring",
                    "quotes": [{"src_id": src_id, "page_no": 1, "quoted_text": "42", "clipped": false}]
                }),
            )
        } else {
            (
                "/profiles/alex/notes".to_string(),
                json!({
                    "kind": "note", "body": "Created",
                    "quotes": [{"src_id": src_id, "page_no": 1, "quoted_text": "42", "clipped": false}]
                }),
            )
        };
        let (status, body) = req_as(&a, "alex", Method::POST, &uri, Some(payload)).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["detail"]["message"],
            "quote quoted_text must match whole words on the cited page."
        );
    }

    // 2. Partial page-only excerpt computes clipped=true (ignoring caller clipped=false),
    //    and full-page quote computes clipped=false (ignoring caller clipped=true),
    //    on both text_layer (page 1) and OCR (page 2), for both create and correction.
    for (page_no, requested, expected_text, caller_clipped, expected_clipped) in [
        (1, "reading 142", "reading: 142", false, true),
        (
            1,
            "Synthetic reading: 142 mg/dL",
            "Synthetic reading: 142 mg/dL",
            true,
            false,
        ),
        (2, "6 weeks", "6 weeks", false, true),
        (2, "Follow-up in 6 weeks", "Follow-up in 6 weeks", true, false),
    ] {
        let (status, created) = req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({
                "kind": "note", "body": "Created note",
                "quotes": [{
                    "src_id": src_id,
                    "page_no": page_no,
                    "quoted_text": requested,
                    "clipped": caller_clipped
                }]
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "create p{page_no} {requested}: {created}");
        assert_eq!(created["quotes"][0]["quoted_text"], expected_text);
        assert_eq!(created["quotes"][0]["clipped"], expected_clipped);

        let (status, corrected) = req_as(
            &a,
            "alex",
            Method::POST,
            &format!("/profiles/alex/notes/{current_note_id}/correct"),
            Some(json!({
                "kind": "note", "body": "Corrected note", "reason": "Verify clipping",
                "quotes": [{
                    "src_id": src_id,
                    "page_no": page_no,
                    "quoted_text": requested,
                    "clipped": caller_clipped
                }]
            })),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "correct p{page_no} {requested}: {corrected}"
        );
        assert_eq!(corrected["quotes"][0]["quoted_text"], expected_text);
        assert_eq!(corrected["quotes"][0]["clipped"], expected_clipped);
        current_note_id = corrected["id"].as_str().expect("new note id").to_string();
    }

    // 3. Scanned page without text/OCR layer is rejected on create and correct.
    for (uri, extra) in [
        ("/profiles/alex/notes".to_string(), None),
        (
            format!("/profiles/alex/notes/{current_note_id}/correct"),
            Some("Scan test"),
        ),
    ] {
        let mut payload = json!({
            "kind": "note", "body": "Scan note",
            "quotes": [{"src_id": scan_src, "page_no": 1, "quoted_text": "Manual transcription"}]
        });
        if let Some(reason) = extra {
            payload["reason"] = json!(reason);
        }
        let (status, body) = req_as(&a, "alex", Method::POST, &uri, Some(payload)).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains("cannot be verified"), "{body}");
    }

    // 4. Page out of range (0 and > document.pages) is rejected on create and correct.
    for bad_page in [0, 3] {
        let (status, body) = req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({
                "kind": "note", "body": "Bad page",
                "quotes": [{"src_id": src_id, "page_no": bad_page, "quoted_text": "Synthetic"}]
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "page {bad_page}: {body}");
    }

    // 5. Document the reader cannot see (another profile's document) is rejected with 404.
    for (uri, extra) in [
        ("/profiles/alex/notes".to_string(), None),
        (
            format!("/profiles/alex/notes/{current_note_id}/correct"),
            Some("Hidden doc"),
        ),
    ] {
        let mut payload = json!({
            "kind": "note", "body": "Hidden doc note",
            "quotes": [{"src_id": sam_src, "page_no": 1, "quoted_text": "Private Sam excerpt"}]
        });
        if let Some(reason) = extra {
            payload["reason"] = json!(reason);
        }
        let (status, body) = req_as(&a, "alex", Method::POST, &uri, Some(payload)).await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    // 6. Overlong page-only quote (> 2000 chars) is rejected with 422.
    let overlong = "a".repeat(2001);
    let (status, body) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note", "body": "Overlong quote",
            "quotes": [{"src_id": src_id, "page_no": 1, "quoted_text": overlong}]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("2000"), "{body}");

    // 7. Existing stored notes with legacy quote rows remain readable (flip clipped to true to prove stored value is read).
    sqlx::query("update note_quote set quoted_text = 'Legacy stored excerpt', clipped = true where note_id = $1")
        .bind(Uuid::parse_str(&current_note_id)?)
        .execute(&a.rt.pool)
        .await?;
    let (status, detail) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/notes/{current_note_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["quotes"][0]["quoted_text"], "Legacy stored excerpt");
    assert_eq!(detail["quotes"][0]["clipped"], true);
    Ok(())
}

#[tokio::test]
async fn page_only_note_quotes_ignore_hidden_words_and_fall_back_without_word_blob() -> R {
    use ownhealth_core::blobs::{BlobOwner, sha256_hex_to_bytes};
    use ownhealth_core::provenance::{SrcIn, create_src};

    let a = app().await?;
    let alex = a.family.profile("alex");

    let mut bytes = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
    bytes.extend_from_slice(b"\n% page-only hidden words fixture\n");
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), &bytes)?;
    let doc_id: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
         values ($1, $2, decode($3, 'hex'), 'hidden-words.pdf', 'application/pdf', $4, 2, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .bind(sha)
    .bind(i64::try_from(bytes.len())?)
    .fetch_one(&a.rt.pool)
    .await?;

    // Page 1: PDF text layer with a stored word blob containing one hidden word alongside visible words.
    // text_content includes the hidden word, matching how the PDF importer populates document_page.text_content.
    let words = json!({"words": [
        {"text": "Glucose", "x0": 10, "top": 20, "x1": 50, "bottom": 30},
        {"text": "92", "x0": 55, "top": 20, "x1": 70, "bottom": 30},
        {"text": "mg/dL", "x0": 75, "top": 20, "x1": 110, "bottom": 30},
        {"text": "HiddenPrompt", "x0": 120, "top": 20, "x1": 180, "bottom": 30, "hidden": "white_on_white"}
    ]});
    let words_hash =
        a.rt.blobs
            .put_bytes(BlobOwner::Profile(alex), &serde_json::to_vec(&words)?)?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, word_layer, words_blob, text_content) \
         values ($1, 1, 595, 842, true, 'text_layer', $2, 'Glucose 92 mg/dL HiddenPrompt'), \
                ($1, 2, 595, 842, true, 'text_layer', null, 'Fallback text only')",
    )
    .bind(doc_id)
    .bind(sha256_hex_to_bytes(&words_hash)?)
    .execute(&a.rt.pool)
    .await?;

    let src_id = create_src(
        &mut *a.rt.pool.acquire().await?,
        &SrcIn {
            profile_id: Some(alex),
            document_id: Some(doc_id),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;

    // 1. Quoting the hidden word on page 1 must be rejected with 422.
    let (status, body) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Hidden word attempt",
            "quotes": [{"src_id": src_id, "page_no": 1, "quoted_text": "HiddenPrompt"}]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "hidden word accepted: {body}");

    // 2. Quoting all visible words on page 1 must succeed with clipped = false.
    let (status, created) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "All visible words",
            "quotes": [{"src_id": src_id, "page_no": 1, "quoted_text": "Glucose 92 mg/dL", "clipped": true}]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["quotes"][0]["quoted_text"], "Glucose 92 mg/dL");
    assert_eq!(created["quotes"][0]["clipped"], false);

    // 3. Quoting a strict subset of visible words on page 1 must succeed with clipped = true.
    let (status, partial) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Partial visible words",
            "quotes": [{"src_id": src_id, "page_no": 1, "quoted_text": "Glucose 92", "clipped": false}]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{partial}");
    assert_eq!(partial["quotes"][0]["quoted_text"], "Glucose 92");
    assert_eq!(partial["quotes"][0]["clipped"], true);

    // 4. Page 2 has text_layer_ok = true and no words_blob: falls back to text_content.
    let (status, fallback_full) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Fallback full page",
            "quotes": [{"src_id": src_id, "page_no": 2, "quoted_text": "Fallback text only", "clipped": true}]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{fallback_full}");
    assert_eq!(fallback_full["quotes"][0]["clipped"], false);

    let (status, fallback_partial) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Fallback partial page",
            "quotes": [{"src_id": src_id, "page_no": 2, "quoted_text": "Fallback text", "clipped": false}]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{fallback_partial}");
    assert_eq!(fallback_partial["quotes"][0]["clipped"], true);

    Ok(())
}

#[tokio::test]
async fn page_only_note_quote_unopenable_sensitive_doc_returns_identical_404() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::provenance::{SrcIn, create_src};

    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    grant_note_document_text(&a).await?;
    let alex = a.family.profile("alex");

    let mut bytes = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
    bytes.extend_from_slice(b"\n% sensitive doc quote 404 fixture\n");
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), &bytes)?;
    let doc_id: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, status) \
         values ($1, $2, decode($3, 'hex'), 'sensitive-quote.pdf', 'application/pdf', $4, 1, 'other', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .bind(sha)
    .bind(i64::try_from(bytes.len())?)
    .fetch_one(&a.rt.pool)
    .await?;

    let mut c = a.rt.pool.acquire().await?;
    seed_quote_page(&mut c, doc_id, "Sensitive procedure excerpt.").await?;
    let sensitive_src = create_src(
        &mut c,
        &SrcIn {
            profile_id: Some(alex),
            document_id: Some(doc_id),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    sqlx::query(
        "insert into procedure (profile_id, text, src_id, sensitivity, fhir) \
         values ($1, 'Synthetic sensitive procedure', $2, array['reproductive'], '{}'::jsonb)",
    )
    .bind(alex)
    .bind(&sensitive_src)
    .execute(&mut *c)
    .await?;
    drop(c);

    // Caregiver without read:sensitive gets the exact same 404 for a sensitive doc on Alex's profile
    // as for a completely missing source id.
    let (s_sensitive, body_sensitive) = req_as(
        &a,
        "sam",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Attempt to quote sensitive doc",
            "quotes": [{"src_id": sensitive_src, "page_no": 1, "quoted_text": "Sensitive procedure excerpt."}]
        })),
    )
    .await?;
    let (s_missing, body_missing) = req_as(
        &a,
        "sam",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({
            "kind": "note",
            "body": "Attempt to quote missing doc",
            "quotes": [{"src_id": "src_missing_0000", "page_no": 1, "quoted_text": "Sensitive procedure excerpt."}]
        })),
    )
    .await?;
    assert_eq!(s_sensitive, StatusCode::NOT_FOUND, "{body_sensitive}");
    assert_eq!(s_missing, StatusCode::NOT_FOUND, "{body_missing}");
    assert_eq!(body_sensitive, body_missing);

    Ok(())
}

// ------------------------------------------- narratives, briefs, visit prep and citations ----

async fn add_condition(a: &App, text: &str, sensitivity: &[&str]) -> anyhow::Result<String> {
    let (s, body) = req_as(
        a,
        "alex",
        Method::POST,
        "/profiles/alex/records/condition",
        Some(json!({"text": text, "sensitivity": sensitivity})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    Ok(body["src"].as_str().context("condition src")?.to_owned())
}

#[tokio::test]
async fn profile_narrative_has_one_current_version_and_a_comparable_history() -> R {
    let a = app().await?;
    let (s, first) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(
            json!({"kind": "profile_narrative", "title": "About me", "body": "Synthetic line one\nSynthetic line two"}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    // A second narrative replaces the first: one current version per profile.
    let (s, second) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(
            json!({"kind": "profile_narrative", "body": "Synthetic line one\nSynthetic line three",
                    "supersedes": first["id"]}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    assert_eq!(second["supersedes"], first["id"]);
    // A stale expected version is refused.
    let (s, _) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "profile_narrative", "body": "Synthetic", "supersedes": first["id"]})),
    )
    .await?;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, list) = req_as(
        &a,
        "alex",
        Method::GET,
        "/profiles/alex/notes?kind=profile_narrative",
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(list["items"].as_array().map(Vec::len), Some(1));
    // A correction keeps the kind and makes a third version; the history has all three, newest first.
    let id = second["id"].as_str().context("id")?;
    let (s, third) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{id}/correct"),
        Some(json!({"kind": "profile_narrative", "body": "Synthetic line four", "reason": "Updated"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{third}");
    let (s, history) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/notes/{}/history", third["id"].as_str().context("id")?),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{history}");
    let bodies: Vec<&str> = history["items"]
        .as_array()
        .context("items")?
        .iter()
        .filter_map(|v| v["body"].as_str())
        .collect();
    assert_eq!(
        bodies,
        [
            "Synthetic line four",
            "Synthetic line one\nSynthetic line three",
            "Synthetic line one\nSynthetic line two"
        ]
    );
    // Sam has no grant on this narrative's records: the history is unknown, exactly like a missing
    // note's.
    let hidden = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes/{id}/history"),
        None,
    )
    .await?;
    let missing_id = Uuid::new_v4().to_string();
    let missing = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes/{missing_id}/history"),
        None,
    )
    .await?;
    assert_eq!(hidden.0, StatusCode::NOT_FOUND, "{}", hidden.1);
    assert_alike("sam narrative history", &hidden, &missing, (id, &missing_id));
    Ok(())
}

#[tokio::test]
async fn doctor_briefs_are_long_and_visit_prep_follows_its_appointment() -> R {
    let a = app().await?;
    let (s, brief) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "doctor_brief", "body": "b".repeat(20_000)})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{brief}");
    let (s, _) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "doctor_brief", "body": "b".repeat(24_001)})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    let (s, appointment) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/appointments",
        Some(json!({"title": "Synthetic review", "starts_at": "2030-02-12T10:30:00+01:00"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{appointment}");
    let first = appointment["id"].as_str().context("appointment id")?.to_owned();
    // Only kinds about a visit can point at an appointment.
    let (s, err) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "current_state", "body": "Synthetic", "appointment_id": first})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert!(err.to_string().contains("visit_prep"), "{err}");
    let (s, prep) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "visit_prep", "body": "Synthetic questions", "appointment_id": first})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{prep}");
    assert_eq!(prep["appointment_id"], json!(first));

    // A corrected appointment is a new version; its prep stays linked through the version chain.
    let (s, moved) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/appointments/{first}/correct"),
        Some(
            json!({"title": "Synthetic review", "starts_at": "2030-02-13T10:30:00+01:00",
                    "keep_link": true, "reason": "Moved"}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{moved}");
    let second = moved["id"].as_str().context("new appointment id")?;
    for id in [first.as_str(), second] {
        let (s, list) = req_as(
            &a,
            "alex",
            Method::GET,
            &format!("/profiles/alex/notes?appointment_id={id}"),
            None,
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{list}");
        let ids: Vec<&Value> = list["items"]
            .as_array()
            .context("items")?
            .iter()
            .map(|v| &v["id"])
            .collect();
        assert_eq!(ids, [&prep["id"]], "{id}");
    }
    // A superseded appointment can no longer be linked by a new note.
    let (s, _) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "visit_prep", "body": "Synthetic", "appointment_id": first})),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn note_citations_follow_the_reader_and_survive_an_edit_that_cannot_see_them() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    sqlx::query("update profile_grant set role = 'caregiver' where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let open = add_condition(&a, "Synthetic open condition", &[]).await?;
    let hidden = add_condition(&a, "Synthetic private condition", &["mental_health"]).await?;
    let (s, note) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "doctor_brief", "body": "Synthetic brief", "sources": [open, hidden, open]})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{note}");
    assert_eq!(note["sources"], json!([open, hidden]));
    let id = note["id"].as_str().context("id")?.to_owned();

    // Sam cannot open the sensitive record, so its citation is not shown to Sam.
    let (s, seen) = req_as(&a, "sam", Method::GET, &format!("/profiles/alex/notes/{id}"), None).await?;
    assert_eq!(s, StatusCode::OK, "{seen}");
    assert_eq!(seen["sources"], json!([open]));
    // Sam cannot cite it either.
    let (s, _) = req_as(
        &a,
        "sam",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Synthetic", "sources": [hidden]})),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // Sam's edit drops every citation Sam can see; the one Sam cannot see stays.
    let (s, edited) = req_as(
        &a,
        "sam",
        Method::POST,
        &format!("/profiles/alex/notes/{id}/correct"),
        Some(json!({"kind": "doctor_brief", "body": "Synthetic brief, edited", "sources": [], "reason": "Edit"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{edited}");
    assert_eq!(edited["sources"], json!([]));
    let new_id = edited["id"].as_str().context("id")?;
    let (_, owner_view) = req_as(&a, "alex", Method::GET, &format!("/profiles/alex/notes/{new_id}"), None).await?;
    assert_eq!(owner_view["sources"], json!([hidden]));
    // Without a sources list, a correction keeps the earlier citations.
    let (s, kept) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{new_id}/correct"),
        Some(json!({"kind": "doctor_brief", "body": "Synthetic brief, again", "reason": "Wording"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{kept}");
    assert_eq!(kept["sources"], json!([hidden]));
    // Another profile's source cannot be cited here.
    let (s, sam_note) = req_as(
        &a,
        "sam",
        Method::POST,
        "/profiles/sam/notes",
        Some(json!({"kind": "note", "body": "Synthetic"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{sam_note}");
    let (s, _) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Synthetic", "sources": [sam_note["src"]]})),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn a_note_edit_keeps_its_appointment_link_when_rescheduled_or_hidden() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    sqlx::query("update profile_grant set role = 'caregiver' where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let mut links = Vec::new();
    for sensitivity in [json!([]), json!(["mental_health"])] {
        let (s, appointment) = req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/appointments",
            Some(
                json!({"title": "Synthetic review", "starts_at": "2030-03-12T10:30:00+01:00",
                        "sensitivity": sensitivity}),
            ),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{appointment}");
        let appointment = appointment["id"].as_str().context("appointment id")?.to_owned();
        let (s, prep) = req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({"kind": "visit_prep", "body": "Synthetic questions", "appointment_id": appointment})),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{prep}");
        links.push((appointment, prep["id"].as_str().context("note id")?.to_owned()));
    }

    // The open appointment moves to a new version; the prep note saved with its old link follows it
    // to the new one.
    let (open_appointment, open_prep) = &links[0];
    let (s, moved) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/appointments/{open_appointment}/correct"),
        Some(
            json!({"title": "Synthetic review", "starts_at": "2030-03-13T10:30:00+01:00",
                    "keep_link": true, "reason": "Moved"}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{moved}");
    let (s, edited) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{open_prep}/correct"),
        Some(json!({"kind": "visit_prep", "body": "Synthetic questions, updated",
                    "appointment_id": open_appointment, "reason": "Added a question"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{edited}");
    assert_eq!(edited["appointment_id"], moved["id"]);

    // Sam cannot see the sensitive appointment, so Sam's copy shows no link; Sam's edit keeps it.
    let (hidden_appointment, hidden_prep) = &links[1];
    let (s, seen) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes/{hidden_prep}"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{seen}");
    assert_eq!(seen["appointment_id"], Value::Null);
    let (s, edited) = req_as(
        &a,
        "sam",
        Method::POST,
        &format!("/profiles/alex/notes/{hidden_prep}/correct"),
        Some(json!({"kind": "visit_prep", "body": "Synthetic questions from Sam",
                    "appointment_id": null, "reason": "Added a question"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{edited}");
    let new_id = edited["id"].as_str().context("new note id")?;
    let (s, owner_view) = req_as(&a, "alex", Method::GET, &format!("/profiles/alex/notes/{new_id}"), None).await?;
    assert_eq!(s, StatusCode::OK, "{owner_view}");
    assert_eq!(owner_view["appointment_id"], json!(hidden_appointment));
    Ok(())
}

/// A writer who does not see every appointment cannot fill an appointment slot they see empty on an
/// existing note: it may hold one hidden from them, which the new version would lose. They get the
/// same refusal whether or not one is hidden; the note keeps its link, and the owner may set one.
#[tokio::test]
async fn choosing_an_appointment_where_a_note_shows_none_keeps_a_hidden_one() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    sqlx::query("update profile_grant set role = 'caregiver' where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let mut appointments = Vec::new();
    for sensitivity in [json!(["mental_health"]), json!([])] {
        let (s, row) = req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/appointments",
            Some(
                json!({"title": "Synthetic review", "starts_at": "2030-04-02T09:00:00+02:00",
                        "sensitivity": sensitivity}),
            ),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{row}");
        appointments.push(row["id"].as_str().context("appointment id")?.to_owned());
    }
    let (hidden, open) = (appointments[0].clone(), appointments[1].clone());
    let mut notes = Vec::new();
    for link in [json!(hidden), Value::Null] {
        let (s, row) = req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({"kind": "visit_prep", "body": "Synthetic questions", "appointment_id": link})),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{row}");
        notes.push(row["id"].as_str().context("note id")?.to_owned());
    }
    let (linked, unlinked) = (notes[0].clone(), notes[1].clone());

    let mut answers = Vec::new();
    for note in [&linked, &unlinked] {
        let answer = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("/profiles/alex/notes/{note}/correct"),
            Some(json!({"kind": "visit_prep", "body": "Synthetic questions from Sam",
                        "appointment_id": open, "reason": "Linked the review"})),
        )
        .await?;
        assert_eq!(answer.0, StatusCode::FORBIDDEN, "{}", answer.1);
        assert_eq!(answer.1["detail"]["code"], "insufficient_scope", "{}", answer.1);
        answers.push(answer);
    }
    assert_eq!(
        answers[0], answers[1],
        "a hidden appointment changes nothing in the refusal"
    );

    let (s, owner_view) = req_as(&a, "alex", Method::GET, &format!("/profiles/alex/notes/{linked}"), None).await?;
    assert_eq!(s, StatusCode::OK, "{owner_view}");
    assert_eq!(
        (&owner_view["status"], &owner_view["appointment_id"]),
        (&json!("current"), &json!(hidden))
    );
    let (s, owner_edit) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{unlinked}/correct"),
        Some(
            json!({"kind": "visit_prep", "body": "Synthetic questions", "appointment_id": open,
                    "reason": "Linked the review"}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{owner_edit}");
    assert_eq!(owner_edit["appointment_id"], json!(open));
    Ok(())
}

#[tokio::test]
async fn a_note_edit_keeps_the_links_its_writer_cannot_see_and_follows_corrected_ones() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let visit = sensitive_visit(&a).await?;
    let mut relatives = Vec::new();
    for body in [
        json!({"relationship": "SIS", "sensitivity": ["mental_health"]}),
        json!({"relationship": "FTH"}),
    ] {
        let (s, row) = req_as(&a, "alex", Method::POST, "/profiles/alex/family", Some(body)).await?;
        assert_eq!(s, StatusCode::CREATED, "{row}");
        relatives.push(row["id"].as_str().context("relative id")?.to_owned());
    }
    let (hidden_relative, open_relative) = (relatives[0].clone(), relatives[1].clone());
    let (s, note) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(
            json!({"kind": "visit_note", "body": "Synthetic visit", "visit_id": visit,
                    "relative_ids": [hidden_relative, open_relative]}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{note}");
    let note_id = id_of(&note);
    let (s, seen) = req_as(&a, "sam", Method::GET, &format!("/profiles/alex/notes/{note_id}"), None).await?;
    assert_eq!(s, StatusCode::OK, "{seen}");
    assert_eq!(seen["visit_id"], Value::Null);
    assert_eq!(seen["relative_ids"], json!([open_relative]));
    // Alex corrects the open relative after Sam opened the note.
    let (s, corrected) = req_as(
        &a,
        "alex",
        Method::PUT,
        &format!("/profiles/alex/family/{open_relative}"),
        Some(json!({"relationship": "FTH", "reason": "Synthetic correction"})),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{corrected}");
    let corrected = id_of(&corrected);
    assert_ne!(corrected, open_relative);
    // Sam saves what Sam saw.
    let (s, edited) = req_as(
        &a,
        "sam",
        Method::POST,
        &format!("/profiles/alex/notes/{note_id}/correct"),
        Some(
            json!({"kind": "visit_note", "body": "Synthetic visit, edited", "visit_id": seen["visit_id"],
                    "relative_ids": seen["relative_ids"], "reason": "Synthetic"}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{edited}");
    assert_eq!(edited["visit_id"], Value::Null, "{edited}");
    assert_eq!(edited["relative_ids"], json!([corrected]), "{edited}");
    let (_, owner_view) = req_as(
        &a,
        "alex",
        Method::GET,
        &format!("/profiles/alex/notes/{}", id_of(&edited)),
        None,
    )
    .await?;
    assert_eq!(
        owner_view["visit_id"],
        json!(visit),
        "the visit Sam cannot see stays linked"
    );
    assert_eq!(
        owner_view["relative_ids"],
        json!([corrected, hidden_relative]),
        "the corrected relative is followed and the hidden one kept"
    );
    // Linking a record Sam cannot see is refused like linking one that does not exist. The visit
    // slot shows empty to Sam, so any visit is refused for scope, hidden or missing alike.
    for (field, hidden) in [("visit_id", json!(visit)), ("relative_ids", json!([hidden_relative]))] {
        let mut body = json!({"kind": "visit_note", "body": "Synthetic", "reason": "Synthetic"});
        body[field] = hidden;
        let h = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("/profiles/alex/notes/{}/correct", id_of(&edited)),
            Some(body.clone()),
        )
        .await?;
        let missing = Uuid::new_v4();
        body[field] = if field == "visit_id" {
            json!(missing)
        } else {
            json!([missing])
        };
        let m = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("/profiles/alex/notes/{}/correct", id_of(&edited)),
            Some(body),
        )
        .await?;
        let expected = if field == "visit_id" {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(h.0, expected, "{}", h.1);
        assert_eq!(h, m, "{field}");
    }
    Ok(())
}

#[tokio::test]
async fn replacing_a_singleton_keeps_the_citations_its_writer_cannot_open() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let open = add_condition(&a, "Synthetic open condition", &[]).await?;
    let other = add_condition(&a, "Synthetic other condition", &[]).await?;
    let hidden = add_condition(&a, "Synthetic private condition", &["mental_health"]).await?;
    for kind in ["current_state", "profile_narrative"] {
        let (s, head) = req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({"kind": kind, "body": "Synthetic first", "sources": [open, hidden]})),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{head}");
        let (s, seen) = req_as(
            &a,
            "sam",
            Method::GET,
            &format!("/profiles/alex/notes/{}", id_of(&head)),
            None,
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{seen}");
        assert_eq!(seen["sources"], json!([open]));
        let (s, next) = req_as(
            &a,
            "sam",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({"kind": kind, "body": "Synthetic second", "sources": [other], "supersedes": head["id"]})),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{next}");
        assert_eq!(next["sources"], json!([other]), "{next}");
        let (_, owner_view) = req_as(
            &a,
            "alex",
            Method::GET,
            &format!("/profiles/alex/notes/{}", id_of(&next)),
            None,
        )
        .await?;
        assert_eq!(owner_view["sources"], json!([other, hidden]), "{kind}");
    }
    Ok(())
}

#[tokio::test]
async fn starting_a_singleton_needs_read_sensitive() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    for kind in ["current_state", "profile_narrative"] {
        let (s, refused) = req_as(
            &a,
            "sam",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({"kind": kind, "body": "Synthetic start"})),
        )
        .await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{refused}");
        let what = if kind == "current_state" {
            "the current-state note"
        } else {
            "the profile narrative"
        };
        assert_eq!(refused["detail"]["code"], "insufficient_scope", "{refused}");
        assert_eq!(
            refused["detail"]["message"],
            format!("Starting {what} needs read:sensitive, because an earlier version may hold sensitive text."),
        );
        let (s, started) = req_as(
            &a,
            "alex",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({"kind": kind, "body": "Synthetic start"})),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{started}");
        // Once Sam can see the current version, Sam can replace it.
        let (s, replaced) = req_as(
            &a,
            "sam",
            Method::POST,
            "/profiles/alex/notes",
            Some(json!({"kind": kind, "body": "Synthetic next", "supersedes": started["id"]})),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{replaced}");
    }
    Ok(())
}

// ------------------------------------------------ notes: nothing hidden leaks, anywhere ----

/// One MCP tool call with a bearer token: the JSON-RPC `result` (`structuredContent`, `isError`),
/// waited out and called again while the token's rate limit answers.
async fn mcp_call(a: &App, token: &str, tool: &str, args: Value) -> anyhow::Result<Value> {
    loop {
        let result = mcp_call_once(a, token, tool, args.clone()).await?;
        match result["structuredContent"]["retry_after_s"].as_f64() {
            Some(wait) if result["structuredContent"]["code"] == "rate_limited" => {
                tokio::time::sleep(std::time::Duration::from_secs_f64(wait + 0.05)).await;
            }
            _ => return Ok(result),
        }
    }
}

async fn mcp_call_once(a: &App, token: &str, tool: &str, args: Value) -> anyhow::Result<Value> {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": args,
                   "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                             "io.modelcontextprotocol/clientCapabilities": {}}}});
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", tool)
        .body(Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let v: Value = serde_json::from_slice(&bytes).with_context(|| format!("{tool} returned invalid JSON"))?;
    // A JSON-RPC error never reached the tool, so it proves nothing about what the tool reveals.
    anyhow::ensure!(
        v["result"].is_object() && v["result"]["structuredContent"].is_object(),
        "{tool} returned no tool result: {v}"
    );
    Ok(v["result"].clone())
}

/// What an agent sees of a tool answer: an error as it is, a success without its clock fields.
fn mcp_seen(result: &Value) -> Value {
    let mut seen = result["structuredContent"].clone();
    if let Some(map) = seen.as_object_mut() {
        map.shift_remove("generated_at");
        map.shift_remove("as_of");
    }
    json!({"error": result["isError"], "content": seen})
}

/// An MCP token of `user` on `profiles`, with every scope but read:sensitive.
async fn agent_token(
    a: &App,
    user: &str,
    profiles: &[&str],
    identity_mode: &'static str,
) -> anyhow::Result<(String, Uuid)> {
    let mut c = a.rt.pool.acquire().await?;
    let scopes = ownhealth_core::access::all_scopes()
        .into_iter()
        .filter(|s| s != "read:sensitive")
        .collect();
    let tok = create_token(
        &mut c,
        &TokenIn {
            user_id: a.family.user(user),
            label: "Synthetic agent · test",
            profile_ids: profiles.iter().map(|p| a.family.profile(p)).collect(),
            scopes,
            default_profile: None,
            days: 7,
            identity_mode,
            lang: "en",
            units: "si",
        },
    )
    .await?;
    // This walk makes a few hundred calls and dozens of proposals; the limits are not under test.
    sqlx::query("update api_token set rate_per_min = 100000, proposals_per_day = 10000 where id = $1")
        .bind(tok.id)
        .execute(&mut *c)
        .await?;
    Ok((tok.plaintext, tok.id))
}

/// An agent that cannot read document text cannot keep a note's excerpts, so its correction is
/// refused when it is proposed, not queued for a review that can only fail. A note without excerpts
/// still takes a proposal from the same token.
#[tokio::test]
async fn an_agent_correction_that_cannot_keep_the_excerpts_is_refused_when_proposed() -> R {
    let a = app().await?;
    let (_, quoted) = quoted_note(&a, "other", json!({})).await?;
    let (s, plain) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Synthetic note without excerpts"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{plain}");
    let mut c = a.rt.pool.acquire().await?;
    let tok = create_token(
        &mut c,
        &TokenIn {
            user_id: a.family.user("alex"),
            label: "Synthetic agent · test",
            profile_ids: vec![a.family.profile("alex")],
            scopes: ownhealth_core::access::all_scopes()
                .into_iter()
                .filter(|s| s != "read:documents_text")
                .collect(),
            default_profile: None,
            days: 7,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    drop(c);
    for (note, refused) in [(quoted.to_string(), true), (id_of(&plain), false)] {
        let read = mcp_call(&a, &tok.plaintext, "get_note", json!({"profile": "alex", "id": note})).await?;
        let version = read["structuredContent"]["data"]["note"]["version"].clone();
        assert!(version.is_string(), "{read}");
        let proposed = mcp_call(
            &a,
            &tok.plaintext,
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "correct",
                   "target": {"id": note, "version": version}, "reason": "Synthetic wording",
                   "fields": {"body": "Synthetic corrected text"}}),
        )
        .await?;
        if refused {
            assert_eq!(proposed["structuredContent"]["code"], "scope_missing", "{proposed}");
        } else {
            assert_eq!(
                proposed["structuredContent"]["data"]["status"], "queued_for_review",
                "{proposed}"
            );
        }
    }
    Ok(())
}

/// `probe` answers alike for a hidden thing and a missing one: same status, same body once the
/// two ids are named alike.
fn assert_alike(label: &str, hidden: &(StatusCode, Value), missing: &(StatusCode, Value), ids: (&str, &str)) {
    let norm = |v: &Value, id: &str| v.to_string().replace(id, "<id>");
    assert_eq!(hidden.0, missing.0, "{label}: status tells hidden from missing");
    assert_eq!(
        norm(&hidden.1, ids.0),
        norm(&missing.1, ids.1),
        "{label}: body tells hidden from missing"
    );
}

/// No hidden id, title, text or reason appears anywhere in an answer.
fn assert_clean(label: &str, answer: &Value, secrets: &[String]) {
    let text = answer.to_string();
    for secret in secrets {
        assert!(!text.contains(secret.as_str()), "{label} shows {secret}: {text}");
    }
}

fn id_of(v: &Value) -> String {
    v["id"].as_str().map(str::to_owned).unwrap_or_default()
}

/// Seed, as Alex, what a reader without read:sensitive must never learn about, on `profile`.
struct HiddenSeed {
    note: String,
    directive: String,
}

async fn hidden_seed(a: &App, profile: &str) -> anyhow::Result<HiddenSeed> {
    let (s, note) = req_as(
        a,
        "alex",
        Method::POST,
        &format!("/profiles/{profile}/notes"),
        Some(
            json!({"kind": "doctor_brief", "title": "HIDDEN brief title", "body": "HIDDEN brief body",
                    "sensitivity": ["mental_health"]}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{note}");
    let (s, directive) = req_as(
        a,
        "alex",
        Method::POST,
        &format!("/profiles/{profile}/directives"),
        Some(json!({"title": "HIDDEN directive", "body": "HIDDEN directive body", "sensitivity": ["mental_health"]})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{directive}");
    Ok(HiddenSeed {
        note: id_of(&note),
        directive: id_of(&directive),
    })
}

/// Every note and directive route, for a hidden id and a missing one, as `who` on `profile`.
async fn rest_existence_probes(a: &App, who: &str, profile: &str, seed: &HiddenSeed, secrets: &[String]) -> R {
    let missing = Uuid::new_v4().to_string();
    for (kind, hidden) in [("notes", &seed.note), ("directives", &seed.directive)] {
        let base = format!("/profiles/{profile}/{kind}");
        let mut probes: Vec<(&str, Method, String, Option<Value>)> = vec![
            ("read", Method::GET, String::new(), None),
            (
                "retract",
                Method::POST,
                "/retract".into(),
                Some(json!({"reason": "Synthetic"})),
            ),
        ];
        if kind == "notes" {
            probes.push(("history", Method::GET, "/history".into(), None));
            probes.push((
                "correct",
                Method::POST,
                "/correct".into(),
                Some(json!({"kind": "doctor_brief", "body": "Synthetic", "reason": "Synthetic"})),
            ));
        } else {
            probes.push((
                "correct",
                Method::POST,
                "/correct".into(),
                Some(json!({"title": "Synthetic", "body": "Synthetic", "reason": "Synthetic"})),
            ));
        }
        for (label, method, tail, body) in probes {
            let h = req_as(a, who, method.clone(), &format!("{base}/{hidden}{tail}"), body.clone()).await?;
            let m = req_as(a, who, method, &format!("{base}/{missing}{tail}"), body).await?;
            assert_alike(
                &format!("{who} {kind} {label} on {profile}"),
                &h,
                &m,
                (hidden, &missing),
            );
        }
        for lifecycle in ["current", "history", "all"] {
            let (s, list) = req_as(a, who, Method::GET, &format!("{base}?lifecycle={lifecycle}"), None).await?;
            assert_eq!(s, StatusCode::OK, "{list}");
            assert_clean(&format!("{who} {kind} list {lifecycle} on {profile}"), &list, secrets);
        }
    }
    Ok(())
}

/// Starting a singleton note, by REST and MCP: the answers before and after a hidden one exists.
async fn singleton_probes(a: &App, who: &str, profile: &str, agent: Option<&str>) -> anyhow::Result<Vec<Value>> {
    let mut out = Vec::new();
    for kind in ["current_state", "profile_narrative"] {
        let (s, body) = req_as(
            a,
            who,
            Method::POST,
            &format!("/profiles/{profile}/notes"),
            Some(json!({"kind": kind, "body": "Synthetic start"})),
        )
        .await?;
        out.push(json!({"rest": kind, "status": s.as_u16(), "body": body}));
        if let Some(token) = agent {
            let answer = mcp_call(
                a,
                token,
                "propose_change",
                json!({"profile": profile, "request_id": Uuid::new_v4(), "record_kind": "note", "op": "add",
                       "fields": {"kind": kind, "body": "Synthetic start"}}),
            )
            .await?;
            out.push(json!({"mcp": kind, "seen": mcp_seen(&answer)}));
        }
    }
    Ok(out)
}

#[tokio::test]
async fn a_reader_learns_nothing_hidden_from_any_notes_route_or_tool() -> R {
    ownhealth_mcp::register();
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    // Alex writes everything here, with sensitive access on every profile; Sam reads without it,
    // on Alex's profile as a caregiver, on Lucia's (a minor) as a guardian, and on Carmen's only
    // through an emergency grant.
    for profile in ["alex", "lucia", "carmen"] {
        sqlx::query(
            "update profile_grant set categories = array(select distinct unnest(categories || \
             array['read:summary', 'read:records', 'read:sensitive', 'write:propose'])) \
             where user_id = $1 and profile_id = $2",
        )
        .bind(a.family.user("alex"))
        .bind(a.family.profile(profile))
        .execute(&a.rt.pool)
        .await?;
    }
    sqlx::query(
        "update profile_grant set categories = array['read:summary', 'read:records', 'write:propose'] \
         where user_id = $1 and profile_id = $2",
    )
    .bind(a.family.user("sam"))
    .bind(a.family.profile("lucia"))
    .execute(&a.rt.pool)
    .await?;
    sqlx::query(
        "insert into profile_grant (user_id, profile_id, role, categories, break_glass, expires_at) \
         values ($1, $2, 'caregiver', array['read:summary', 'read:records', 'write:propose'], true, \
         now() + interval '14 days') on conflict (user_id, profile_id) do update \
         set categories = excluded.categories, break_glass = true, expires_at = excluded.expires_at",
    )
    .bind(a.family.user("sam"))
    .bind(a.family.profile("carmen"))
    .execute(&a.rt.pool)
    .await?;
    let (agent, agent_id) = agent_token(&a, "alex", &["alex"], "full").await?;
    let (opaque, opaque_id) = agent_token(&a, "alex", &["alex"], "pseudonymous").await?;
    let (minor_agent, _) = agent_token(&a, "alex", &["lucia"], "full").await?;

    // Starting a current state or narrative where none is seen, before any hidden one exists.
    let before = [
        singleton_probes(&a, "sam", "alex", Some(&agent)).await?,
        singleton_probes(&a, "sam", "carmen", None).await?,
        singleton_probes(&a, "sam", "lucia", Some(&minor_agent)).await?,
    ];

    // ---- what Sam and the agents must never learn about ----
    let alex_seed = hidden_seed(&a, "alex").await?;
    let lucia_seed = hidden_seed(&a, "lucia").await?;
    let carmen_seed = hidden_seed(&a, "carmen").await?;
    for profile in ["alex", "lucia", "carmen"] {
        for kind in ["current_state", "profile_narrative"] {
            let (s, head) = req_as(
                &a,
                "alex",
                Method::POST,
                &format!("/profiles/{profile}/notes"),
                Some(json!({"kind": kind, "body": "HIDDEN head", "sensitivity": ["mental_health"]})),
            )
            .await?;
            assert_eq!(s, StatusCode::CREATED, "{head}");
        }
    }
    // A version chain with a hidden version in the middle: v1 open, v2 sensitive, v3 open.
    let (_, v1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "note", "body": "Synthetic v1"})),
    )
    .await?;
    let (_, v2) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{}/correct", id_of(&v1)),
        Some(json!({"kind": "note", "body": "HIDDEN v2", "sensitivity": ["mental_health"], "reason": "HIDDEN why"})),
    )
    .await?;
    let (s, v3) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/notes/{}/correct", id_of(&v2)),
        Some(json!({"kind": "note", "body": "Synthetic v3", "sensitivity": [], "reason": "HIDDEN reason"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{v3}");
    // An open appointment with a prep note, rescheduled into a sensitive version.
    let (_, a1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/appointments",
        Some(json!({"title": "Synthetic review", "starts_at": "2030-02-12T10:30:00+01:00"})),
    )
    .await?;
    let (_, prep) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "visit_prep", "body": "Synthetic questions", "appointment_id": a1["id"]})),
    )
    .await?;
    let (s, a2) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/appointments/{}/correct", id_of(&a1)),
        Some(
            json!({"title": "HIDDEN appointment", "starts_at": "2030-02-13T10:30:00+01:00",
                    "sensitivity": ["mental_health"], "keep_link": true, "reason": "Moved"}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{a2}");
    // A note linked to a sensitive appointment, a sensitive visit and a sensitive relative.
    let (_, a3) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/appointments",
        Some(
            json!({"title": "HIDDEN visit appointment", "starts_at": "2030-03-12T10:30:00+01:00",
                    "sensitivity": ["mental_health"]}),
        ),
    )
    .await?;
    let visit = sensitive_visit(&a).await?;
    let relative = shared_relative_of_alex(&a, &["mental_health"]).await?;
    let (s, linked) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(
            json!({"kind": "visit_note", "body": "Synthetic linked note", "appointment_id": a3["id"],
                    "visit_id": visit, "relative_ids": [relative]}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{linked}");
    // Twenty records Sam can cite, two Sam cannot, and two notes: one citing a hidden record twice.
    let mut open = Vec::new();
    for i in 0..20 {
        open.push(add_condition(&a, &format!("Synthetic open condition {i}"), &[]).await?);
    }
    let hid = [
        add_condition(&a, "HIDDEN condition one", &["mental_health"]).await?,
        add_condition(&a, "HIDDEN condition two", &["mental_health"]).await?,
    ];
    let (_, plain) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "doctor_brief", "body": "Synthetic plain", "sources": [open[0]]})),
    )
    .await?;
    let (_, cited) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/notes",
        Some(json!({"kind": "doctor_brief", "body": "Synthetic cited", "sources": [open[0], hid[0], hid[1]]})),
    )
    .await?;
    // A directive chain with a hidden version in the middle.
    let (_, d1) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/directives",
        Some(json!({"title": "Synthetic wish", "body": "Synthetic wish text"})),
    )
    .await?;
    let (_, d2) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/directives/{}/correct", id_of(&d1)),
        Some(
            json!({"title": "HIDDEN wish", "body": "HIDDEN wish text", "sensitivity": ["mental_health"],
                    "reason": "HIDDEN wish why"}),
        ),
    )
    .await?;
    let (s, d3) = req_as(
        &a,
        "alex",
        Method::POST,
        &format!("/profiles/alex/directives/{}/correct", id_of(&d2)),
        Some(
            json!({"title": "Synthetic wish", "body": "Synthetic wish text", "sensitivity": [],
                    "reason": "HIDDEN wish reason"}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{d3}");

    let mut secrets: Vec<String> = vec!["HIDDEN".into()];
    secrets.extend([
        alex_seed.note.clone(),
        alex_seed.directive.clone(),
        lucia_seed.note.clone(),
        lucia_seed.directive.clone(),
        carmen_seed.note.clone(),
        carmen_seed.directive.clone(),
        id_of(&v2),
        id_of(&a2),
        id_of(&a3),
        id_of(&d2),
        visit.to_string(),
        relative.to_string(),
    ]);
    secrets.extend(hid.iter().cloned());

    // ---- REST: Sam without read:sensitive (caregiver, guardian of a minor, emergency grant) ----
    rest_existence_probes(&a, "sam", "alex", &alex_seed, &secrets).await?;
    rest_existence_probes(&a, "sam", "lucia", &lucia_seed, &secrets).await?;
    rest_existence_probes(&a, "sam", "carmen", &carmen_seed, &secrets).await?;
    let v3_id = id_of(&v3);
    let (s, history) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes/{v3_id}/history"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{history}");
    assert_clean("sam history", &history, &secrets);
    let shown: Vec<String> = history["items"]
        .as_array()
        .context("items")?
        .iter()
        .map(id_of)
        .collect();
    assert_eq!(
        shown,
        std::slice::from_ref(&v3_id),
        "a history never jumps over a hidden version"
    );
    assert_eq!(history["items"][0]["supersedes"], Value::Null);
    let (_, read) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes/{}", id_of(&linked)),
        None,
    )
    .await?;
    assert_clean("sam linked note", &read, &secrets);
    let (_, read) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes/{}", id_of(&cited)),
        None,
    )
    .await?;
    assert_eq!(read["sources"], json!([open[0]]));
    let missing = Uuid::new_v4().to_string();
    let by_hidden_version = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes?appointment_id={}", id_of(&a2)),
        None,
    )
    .await?;
    let by_missing = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes?appointment_id={missing}"),
        None,
    )
    .await?;
    assert_alike(
        "sam notes by a hidden appointment version",
        &by_hidden_version,
        &by_missing,
        (&id_of(&a2), &missing),
    );
    let (_, by_open) = req_as(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/notes?appointment_id={}", id_of(&a1)),
        None,
    )
    .await?;
    assert_eq!(by_open["items"][0]["id"], prep["id"]);
    // Twenty citations Sam can open fit on either note: the limit says nothing about hidden ones.
    let mut capped = Vec::new();
    for note in [&plain, &cited] {
        let (s, saved) = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("/profiles/alex/notes/{}/correct", id_of(note)),
            Some(json!({"kind": "doctor_brief", "body": "Synthetic edit", "sources": open, "reason": "Edit"})),
        )
        .await?;
        assert_clean("sam capped edit", &saved, &secrets);
        capped.push((s, saved["sources"].clone()));
    }
    assert_eq!(
        capped[0], capped[1],
        "the citation limit tells how many hidden citations exist"
    );
    assert_eq!(capped[0], (StatusCode::CREATED, json!(open)));

    // ---- MCP: an agent without read:sensitive, by id and by opaque handle, and on a minor ----
    for lifecycle in ["current", "history", "all"] {
        for (token, profile) in [(&agent, "alex"), (&minor_agent, "lucia")] {
            for tool in ["list_notes", "list_care_directives"] {
                let answer = mcp_call(&a, token, tool, json!({"profile": profile, "lifecycle": lifecycle})).await?;
                assert_eq!(answer["isError"], json!(false), "{tool}: {answer}");
                assert_clean(&format!("agent {tool} {lifecycle} on {profile}"), &answer, &secrets);
            }
        }
    }
    let tool_pairs = |token: &str, profile: &str, note: &str, directive: &str| {
        let note_target = json!({"id": note, "version": "synthetic"});
        let directive_target = json!({"id": directive, "version": "synthetic"});
        vec![
            (token.to_owned(), "get_note", json!({"profile": profile, "id": note})),
            (
                token.to_owned(),
                "list_care_directives",
                json!({"profile": profile, "id": directive}),
            ),
            (
                token.to_owned(),
                "propose_change",
                json!({"profile": profile, "request_id": "", "record_kind": "note", "op": "correct",
                       "target": note_target, "reason": "Synthetic", "fields": {"body": "Synthetic"}}),
            ),
            (
                token.to_owned(),
                "propose_change",
                json!({"profile": profile, "request_id": "", "record_kind": "note", "op": "retract",
                       "target": note_target, "reason": "Synthetic"}),
            ),
            (
                token.to_owned(),
                "propose_change",
                json!({"profile": profile, "request_id": "", "record_kind": "care_directive", "op": "correct",
                       "target": directive_target, "reason": "Synthetic", "fields": {"body": "Synthetic"}}),
            ),
            (
                token.to_owned(),
                "propose_change",
                json!({"profile": profile, "request_id": "", "record_kind": "care_directive", "op": "retract",
                       "target": directive_target, "reason": "Synthetic"}),
            ),
        ]
    };
    let principal = |id: Uuid| {
        let rt = a.rt.clone();
        async move {
            let mut c = rt.pool.acquire().await?;
            ownhealth_core::access::review_mcp_principal(&mut c, id)
                .await?
                .context("token principal")
        }
    };
    let opaque_principal = principal(opaque_id).await?;
    let secret = a.rt.settings.secret_key.clone();
    let handle = |kind: &str, id: &str| -> anyhow::Result<String> {
        Ok(ownhealth_mcp::v2_contract::record_handle(
            &secret,
            &opaque_principal,
            kind,
            id.parse()?,
        ))
    };
    let missing_id = Uuid::new_v4().to_string();
    let mut cases = vec![
        (
            "by id",
            agent.clone(),
            "alex",
            alex_seed.note.clone(),
            alex_seed.directive.clone(),
            missing_id.clone(),
            missing_id.clone(),
        ),
        (
            "hidden version",
            agent.clone(),
            "alex",
            id_of(&v2),
            id_of(&d2),
            missing_id.clone(),
            missing_id.clone(),
        ),
        (
            "minor",
            minor_agent.clone(),
            "lucia",
            lucia_seed.note.clone(),
            lucia_seed.directive.clone(),
            missing_id.clone(),
            missing_id.clone(),
        ),
    ];
    cases.push((
        "by handle",
        opaque.clone(),
        "alex",
        handle("note", &alex_seed.note)?,
        handle("care_directive", &alex_seed.directive)?,
        handle("note", &missing_id)?,
        handle("care_directive", &missing_id)?,
    ));
    for (label, token, profile, note, directive, missing_note, missing_directive) in cases {
        let hidden = tool_pairs(&token, profile, &note, &directive);
        let absent = tool_pairs(&token, profile, &missing_note, &missing_directive);
        for ((_, tool, mut h_args), (_, _, mut m_args)) in hidden.into_iter().zip(absent) {
            let (h_req, m_req) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
            if tool == "propose_change" {
                h_args["request_id"] = json!(h_req);
                m_args["request_id"] = json!(m_req);
            }
            let (h, m) = (
                mcp_call(&a, &token, tool, h_args.clone()).await?,
                mcp_call(&a, &token, tool, m_args).await?,
            );
            // Both must be the tool's own refusal of an unknown record, not two errors alike for
            // another reason.
            for (which, result) in [("hidden", &h), ("missing", &m)] {
                assert_eq!(
                    (&result["isError"], &result["structuredContent"]["code"]),
                    (&json!(true), &json!("unknown")),
                    "agent {label} {tool} {}: {which} {result}",
                    h_args["op"]
                );
            }
            let (h, m) = (mcp_seen(&h), mcp_seen(&m));
            let named = |v: Value, pairs: &[(&str, &str)]| -> Value {
                let mut text = v.to_string();
                for (from, to) in pairs {
                    text = text.replace(from, to);
                }
                serde_json::from_str(&text).unwrap_or(Value::Null)
            };
            assert_alike(
                &format!("agent {label} {tool} {} {}", h_args["record_kind"], h_args["op"]),
                &(
                    StatusCode::OK,
                    named(h, &[(&directive, "<directive>"), (&h_req, "<request>")]),
                ),
                &(
                    StatusCode::OK,
                    named(m, &[(&missing_directive, "<directive>"), (&m_req, "<request>")]),
                ),
                (&note, &missing_note),
            );
        }
    }
    // An agent reading v3 sees no earlier version: v1 lies behind a hidden one.
    let read = mcp_call(&a, &agent, "get_note", json!({"profile": "alex", "id": v3_id})).await?;
    assert_clean("agent get_note v3", &read, &secrets);
    assert_eq!(read["structuredContent"]["data"]["versions"], json!([]), "{read}");
    let by_hidden_version = mcp_call(
        &a,
        &agent,
        "list_notes",
        json!({"profile": "alex", "appointment_id": id_of(&a2)}),
    )
    .await?;
    let by_missing = mcp_call(
        &a,
        &agent,
        "list_notes",
        json!({"profile": "alex", "appointment_id": missing}),
    )
    .await?;
    assert_alike(
        "agent notes by a hidden appointment version",
        &(StatusCode::OK, mcp_seen(&by_hidden_version)),
        &(StatusCode::OK, mcp_seen(&by_missing)),
        (&id_of(&a2), &missing),
    );
    // Twenty sources the agent can open fit on either note.
    let listed = mcp_call(
        &a,
        &agent,
        "list_notes",
        json!({"profile": "alex", "kind": "doctor_brief"}),
    )
    .await?;
    let rows = listed["structuredContent"]["data"]["notes"]
        .as_array()
        .context("notes")?
        .clone();
    // The REST edits above made a new version of the plain and the cited brief; propose on both.
    let mut proposed = Vec::new();
    for row in rows.iter().filter(|row| row["lifecycle"] == "current") {
        let answer = mcp_call(
            &a,
            &agent,
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "correct",
                   "target": {"id": row["id"], "version": row["version"]}, "reason": "Synthetic",
                   "fields": {"sources": open}}),
        )
        .await?;
        proposed.push(json!({"error": answer["isError"], "status": answer["structuredContent"]["data"]["status"]}));
    }
    assert!(proposed.len() >= 2, "{proposed:?}");
    assert!(
        proposed
            .iter()
            .all(|p| p == &json!({"error": false, "status": "queued_for_review"})),
        "the citation limit tells how many hidden citations exist: {proposed:?}"
    );
    // A change to the note linked to hidden records needs a reviewer who may see them.
    let target = json!({"id": id_of(&linked), "version": ownhealth_mcp::v2_contract::record_version(
        &secret, &principal(agent_id).await?, "note", id_of(&linked).parse()?)});
    let answer = mcp_call(
        &a,
        &agent,
        "propose_change",
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "correct",
               "target": target, "reason": "Synthetic", "fields": {"body": "Synthetic linked note, edited"}}),
    )
    .await?;
    assert_eq!(answer["isError"], json!(false), "{answer}");
    assert_clean("agent proposal receipt", &answer, &secrets);
    let item: Uuid = answer["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("proposal")?
        .parse()?;
    let sensitive: bool = sqlx::query_scalar("select (payload->>'sensitive')::bool from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.rt.pool)
        .await?;
    assert!(
        sensitive,
        "a change kept with hidden links went to a reviewer who cannot see them"
    );

    // ---- starting a singleton: the same answer with and without a hidden one ----
    let after = [
        singleton_probes(&a, "sam", "alex", Some(&agent)).await?,
        singleton_probes(&a, "sam", "carmen", None).await?,
        singleton_probes(&a, "sam", "lucia", Some(&minor_agent)).await?,
    ];
    assert_eq!(before, after, "starting a singleton tells whether a hidden one exists");
    Ok(())
}

/// A sensitive visit on Alex's profile.
async fn sensitive_visit(a: &App) -> anyhow::Result<Uuid> {
    let mut c = a.rt.pool.acquire().await?;
    let src_id = format!("src_vis_{}", ownhealth_core::ids::token_hex(4));
    sqlx::query(
        "insert into src (id, kind, profile_id, actor_kind, label) values ($1, 'manual', $2, 'user', 'visit src')",
    )
    .bind(&src_id)
    .bind(a.family.profile("alex"))
    .execute(&mut *c)
    .await?;
    Ok(sqlx::query_scalar(
        "insert into encounter (profile_id, reason_text, src_id, sensitivity, fhir) \
         values ($1, 'HIDDEN visit', $2, array['mental_health'], '{}'::jsonb) returning id",
    )
    .bind(a.family.profile("alex"))
    .bind(&src_id)
    .fetch_one(&mut *c)
    .await?)
}

/// A note on a value shows only to who may read the value (#624), whichever step gave the note its source:
/// typed with the value, moved by a correction, edited, or added later. A reader without access gets the
/// answer of a missing note.
#[tokio::test]
async fn a_note_on_a_value_shows_only_to_who_may_read_the_value() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let value = |value: &str, extra: Value| {
        let mut body = json!({"name": "Synthetic noted marker", "value": value, "unit": "mg/dL",
                              "category": "laboratory", "effective_at": "2026-03-02T08:30:00+01:00"});
        if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            body.extend(extra.clone());
        }
        body
    };
    let manual = "/profiles/alex/manual-observations";
    let notes = "/profiles/alex/notes";
    let typed = value("42", json!({"note": "Synthetic note on a value"}));
    let (s, first) = req_as(&a, "alex", Method::POST, manual, Some(typed)).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    // a note on nothing stays readable all the way
    let free = json!({"kind": "note", "body": "Synthetic free note"});
    let (s, free) = req_as(&a, "alex", Method::POST, notes, Some(free)).await?;
    assert_eq!(s, StatusCode::CREATED, "{free}");
    let free = free["id"].clone();
    let missing = req_as(&a, "sam", Method::GET, &format!("{notes}/{}", Uuid::new_v4()), None).await?;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);

    let mut shown = Vec::new();
    let mut fixed = first.clone();
    for step in ["typed", "corrected", "edited", "corrected again", "added later"] {
        match step {
            "corrected" | "corrected again" => {
                let to = if step == "corrected" { "43" } else { "44" };
                let body = value(to, json!({"corrects": fixed["id"], "reason": "typo"}));
                let (s, saved) = req_as(&a, "alex", Method::POST, manual, Some(body)).await?;
                assert_eq!(s, StatusCode::CREATED, "{step}: {saved}");
                fixed = saved;
            }
            "edited" => {
                let on_value: Uuid =
                    sqlx::query_scalar("select id from note where status = 'current' and attach_to = $1")
                        .bind(fixed["src"].as_str())
                        .fetch_one(&a.rt.pool)
                        .await?;
                let edit = json!({"kind": "journal", "body": "Synthetic edited note", "reason": "Synthetic"});
                let uri = format!("{notes}/{on_value}/correct");
                let (s, edited) = req_as(&a, "alex", Method::POST, &uri, Some(edit)).await?;
                assert_eq!(s, StatusCode::CREATED, "{step}: {edited}");
            }
            "added later" => {
                let body = json!({"kind": "note", "body": "Synthetic later note", "attach_to": fixed["src"]});
                let (s, added) = req_as(&a, "alex", Method::POST, notes, Some(body)).await?;
                assert_eq!(s, StatusCode::CREATED, "{step}: {added}");
            }
            _ => {}
        }
        let on_values: Vec<Uuid> = sqlx::query_scalar("select id from note where attach_to is not null order by id")
            .fetch_all(&a.rt.pool)
            .await?;
        assert!(!on_values.is_empty(), "{step}");
        let list = req_as(&a, "sam", Method::GET, &format!("{notes}?lifecycle=all"), None).await?;
        assert_eq!(list.0, StatusCode::OK, "{step}: {}", list.1);
        let ids: Vec<&Value> = list.1["items"]
            .as_array()
            .context("items")?
            .iter()
            .map(|n| &n["id"])
            .collect();
        if ids != [&free] {
            shown.push(format!("{step}: list {ids:?}"));
        }
        for id in on_values {
            for uri in [format!("{notes}/{id}"), format!("{notes}/{id}/history")] {
                let read = req_as(&a, "sam", Method::GET, &uri, None).await?;
                if read != missing {
                    shown.push(format!("{step}: {uri} {}", read.0));
                }
            }
        }
    }
    assert!(shown.is_empty(), "{shown:#?}");

    // with access to lab results Sam reads them all
    sqlx::query(
        "update profile_grant set categories = array_append(categories, 'read:labs') \
         where user_id = $1 and profile_id = $2",
    )
    .bind(a.family.user("sam"))
    .bind(a.family.profile("alex"))
    .execute(&a.rt.pool)
    .await?;
    let stored: i64 = sqlx::query_scalar("select count(*) from note where profile_id = $1")
        .bind(a.family.profile("alex"))
        .fetch_one(&a.rt.pool)
        .await?;
    let list = req_as(&a, "sam", Method::GET, &format!("{notes}?lifecycle=all"), None).await?;
    let seen = list.1["items"].as_array().context("items")?.len();
    assert_eq!(i64::try_from(seen)?, stored, "{}", list.1);
    Ok(())
}

/// A transaction that may plant a stored row as an older version left it: clinical rows are immutable.
async fn planting(a: &App) -> anyhow::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// One record of each kind a note can be written on: its name, its source and the scope that opens it.
async fn noted_records(a: &App) -> anyhow::Result<Vec<(&'static str, String, &'static str)>> {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let alex = a.family.profile("alex");
    let value = json!({"name": "Synthetic noted marker", "value": "42", "unit": "mg/dL",
                       "category": "laboratory", "effective_at": "2026-03-02T08:30:00+01:00"});
    let (s, value) = req_as(
        a,
        "alex",
        Method::POST,
        "/profiles/alex/manual-observations",
        Some(value),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{value}");
    let visit = json!({"title": "Synthetic visit", "starts_at": "2026-03-12T10:30:00+01:00"});
    let (s, visit) = req_as(a, "alex", Method::POST, "/profiles/alex/appointments", Some(visit)).await?;
    assert_eq!(s, StatusCode::CREATED, "{visit}");
    let visit_id: Uuid = visit["id"].as_str().context("appointment id")?.parse()?;

    let mut c = a.rt.pool.acquire().await?;
    let src_of = "select src_id from observation where id = $1 union all select src_id from appointment where id = $1";
    let mut records = Vec::new();
    let value_id: Uuid = value["id"].as_str().context("value id")?.parse()?;
    for (name, id, scope) in [
        ("value", value_id, "read:labs"),
        ("appointment", visit_id, "read:records"),
    ] {
        let src: String = sqlx::query_scalar(src_of).bind(id).fetch_one(&mut *c).await?;
        records.push((name, src, scope));
    }
    let src = |kind: &str| SrcIn {
        profile_id: Some(alex),
        import_ref: Some("synthetic-facts.json".into()),
        ..SrcIn::new(kind)
    };
    let medication = create_src(&mut c, &src("manual")).await?;
    sqlx::query(
        "insert into medication_statement (profile_id, kind, name, med_status, src_id, fhir) \
         values ($1, 'medication', 'Synthetic medicine', 'active', $2, '{}'::jsonb)",
    )
    .bind(alex)
    .bind(&medication)
    .execute(&mut *c)
    .await?;
    records.push(("medication", medication, "read:records"));

    let facts = create_src(&mut c, &src("genome_facts")).await?;
    let finding = create_src(&mut c, &src("genome_facts")).await?;
    let dataset: Uuid = sqlx::query_scalar(
        "insert into genome_dataset (profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob, build, \
         owngenome_version, db_versions, src_id) values ($1, 'SYNTH-SAMPLE-1', 'wgs', '1.0', decode('0001', 'hex'), \
         decode('0001', 'hex'), 'GRCh38', '0.1.0', '{}'::jsonb, $2) returning id",
    )
    .bind(alex)
    .bind(&facts)
    .fetch_one(&mut *c)
    .await?;
    sqlx::query(
        "insert into genome_finding (profile_id, dataset_id, fact_id, category, gene, evidence, confidence, \
         sensitive, adult_onset, src_id, fact) \
         values ($1, $2, 'f_0123456789abcdef', 'pgx', 'CYP2C19', 'E1', 'high', false, false, $3, '{}'::jsonb)",
    )
    .bind(alex)
    .bind(dataset)
    .bind(&finding)
    .execute(&mut *c)
    .await?;
    records.push(("finding", finding, "read:genome"));

    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, status) \
         values ($1, $2, decode(repeat('ab', 32), 'hex'), 'synthetic.pdf', 'application/pdf', 1, 'other', 'active') \
         returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .fetch_one(&mut *c)
    .await?;
    let document = SrcIn {
        document_id: Some(doc),
        page_no: Some(1),
        bbox: Some([0.1, 0.2, 0.8, 0.3]),
        ..src("document_region")
    };
    records.push(("document", create_src(&mut c, &document).await?, "read:records"));
    Ok(records)
}

/// Sam's grant on Alex's profile, with exactly these scopes.
async fn sam_reads(a: &App, scopes: &[&str]) -> R {
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(scopes)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// A note of Sam's on this source.
async fn note_by_sam(a: &App, name: &str, attach_to: Option<&str>) -> anyhow::Result<Uuid> {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let alex = a.family.profile("alex");
    let mut c = a.rt.pool.acquire().await?;
    let own = SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(a.family.user("sam")))
    };
    let src = create_src(&mut c, &own).await?;
    Ok(sqlx::query_scalar(
        "insert into note (profile_id, kind, author_kind, author_id, attach_to, body, src_id) \
         values ($1, 'journal', 'person', $2, $3, $4, $5) returning id",
    )
    .bind(alex)
    .bind(a.family.user("sam"))
    .bind(attach_to)
    .bind(format!("Synthetic note on {name}"))
    .bind(src)
    .fetch_one(&mut *c)
    .await?)
}

/// The names of the notes `user` reads, each checked by id, history and source against the list.
async fn notes_read(a: &App, user: &str, noted: &[(&'static str, Uuid)]) -> anyhow::Result<Vec<&'static str>> {
    let uri = "/profiles/alex/notes";
    let missing = req_as(a, user, Method::GET, &format!("{uri}/{}", Uuid::new_v4()), None).await?;
    let (s, list) = req_as(a, user, Method::GET, uri, None).await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let listed = list["items"].as_array().context("items")?;
    let mut read = Vec::new();
    for (name, id) in noted {
        let shown = listed.iter().any(|item| item["id"] == json!(id));
        for uri in [format!("{uri}/{id}"), format!("{uri}/{id}/history")] {
            let answer = req_as(a, user, Method::GET, &uri, None).await?;
            if shown {
                assert_eq!(answer.0, StatusCode::OK, "{user} {name}: {}", answer.1);
            } else {
                assert_eq!(answer, missing, "{user} {name}: {uri}");
            }
        }
        let src: String = sqlx::query_scalar("select src_id from note where id = $1")
            .bind(id)
            .fetch_one(&a.rt.pool)
            .await?;
        let (s, source) = req_as(a, user, Method::GET, &format!("/sources/{src}"), None).await?;
        assert_eq!(s == StatusCode::OK, shown, "{user} {name}: source {source}");
        if shown {
            read.push(*name);
        }
    }
    Ok(read)
}

/// A note shows with the record it is written on, whatever the kind of record, also to who wrote it (#624).
/// The owner reads every note, a note on a record that is gone too.
#[tokio::test]
async fn a_note_shows_with_the_record_it_is_written_on() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let records = noted_records(&a).await?;
    let mut noted = Vec::new();
    for (name, src, _) in &records {
        noted.push((*name, note_by_sam(&a, name, Some(src)).await?));
    }
    noted.push(("gone", note_by_sam(&a, "gone", Some("src_gone0123")).await?));
    noted.push(("status", note_by_sam(&a, "status", Some("status")).await?));
    noted.push(("nothing", note_by_sam(&a, "nothing", None).await?));
    let all: Vec<&str> = noted.iter().map(|(name, _)| *name).collect();

    for scopes in [
        &["read:summary"][..],
        &["read:summary", "read:labs"],
        &["read:summary", "read:records"],
        &["read:summary", "read:genome"],
        &[
            "read:summary",
            "read:labs",
            "read:records",
            "read:genome",
            "read:sensitive",
        ],
    ] {
        sam_reads(&a, scopes).await?;
        let mut expected: Vec<&str> = records
            .iter()
            .filter(|(.., scope)| scopes.contains(scope))
            .map(|(name, ..)| *name)
            .collect();
        expected.extend(["status", "nothing"]);
        assert_eq!(notes_read(&a, "sam", &noted).await?, expected, "{scopes:?}");
        assert_eq!(notes_read(&a, "alex", &noted).await?, all, "the owner, {scopes:?}");
    }

    // a value that becomes sensitive takes its note along, and gives it back
    sam_reads(&a, &["read:summary", "read:labs"]).await?;
    for (labels, expected) in [
        (vec!["reproductive"], vec!["status", "nothing"]),
        (vec![], vec!["value", "status", "nothing"]),
    ] {
        let mut tx = planting(&a).await?;
        sqlx::query("update observation set sensitivity = $2 where src_id = $1")
            .bind(&records[0].1)
            .bind(&labels)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        assert_eq!(notes_read(&a, "sam", &noted).await?, expected, "{labels:?}");
        assert_eq!(notes_read(&a, "alex", &noted).await?, all, "the owner, {labels:?}");
    }
    Ok(())
}

/// A change to a note on a record the writer cannot open answers like a change to no note, and changes
/// nothing. So does a new note on that record, against one on a record that does not exist (#624).
#[tokio::test]
async fn a_note_on_a_closed_record_takes_no_change() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    let records = noted_records(&a).await?;
    let (_, value, _) = &records[0];
    let note = note_by_sam(&a, "value", Some(value)).await?;
    let uri = "/profiles/alex/notes";
    let edit = json!({"kind": "journal", "body": "Synthetic edit", "reason": "Synthetic"});
    let changes = [("correct", edit), ("retract", json!({"reason": "Synthetic"}))];
    for (action, body) in &changes {
        let none = format!("{uri}/{}/{action}", Uuid::new_v4());
        let missing = req_as(&a, "sam", Method::POST, &none, Some(body.clone())).await?;
        let refused = req_as(
            &a,
            "sam",
            Method::POST,
            &format!("{uri}/{note}/{action}"),
            Some(body.clone()),
        )
        .await?;
        assert_eq!(missing.0, StatusCode::NOT_FOUND, "{action}: {}", missing.1);
        assert_eq!(refused, missing, "{action}");
    }
    let on = |src: &str| json!({"kind": "note", "body": "Synthetic new note", "attach_to": src});
    let missing = req_as(&a, "sam", Method::POST, uri, Some(on("src_gone0123"))).await?;
    let refused = req_as(&a, "sam", Method::POST, uri, Some(on(value))).await?;
    assert_eq!(missing.0, StatusCode::NOT_FOUND, "{}", missing.1);
    assert_eq!(refused, missing);
    let stored: Vec<(Uuid, String)> = sqlx::query_as("select id, status from note where attach_to = $1")
        .bind(value)
        .fetch_all(&a.rt.pool)
        .await?;
    assert_eq!(stored, [(note, "current".to_owned())]);

    // with access to the value the same changes go through
    sam_reads(&a, &["read:summary", "read:records", "read:labs"]).await?;
    let (s, added) = req_as(&a, "sam", Method::POST, uri, Some(on(value))).await?;
    assert_eq!(s, StatusCode::CREATED, "{added}");
    let [(_, edit), (_, retract)] = changes;
    let (s, edited) = req_as(&a, "sam", Method::POST, &format!("{uri}/{note}/correct"), Some(edit)).await?;
    assert_eq!(s, StatusCode::CREATED, "{edited}");
    let last = format!("{uri}/{}/retract", edited["id"].as_str().context("note id")?);
    let (s, gone) = req_as(&a, "sam", Method::POST, &last, Some(retract)).await?;
    assert!(s.is_success(), "{s}: {gone}");
    Ok(())
}

/// The list asks the source check once, for all its notes together.
#[tokio::test]
async fn a_list_of_many_notes_asks_the_source_check_once() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::notes::{NoteListFilter, SourceGate, SourceUse, list_notes};
    use ownhealth_core::provenance::{SrcIn, create_src};
    use std::collections::HashSet;
    use std::sync::Mutex;

    struct Counted(Mutex<Vec<usize>>);
    impl SourceGate for Counted {
        fn openable<'a>(
            &'a self,
            _: &'a mut sqlx::PgConnection,
            ids: &'a [String],
            _: SourceUse,
        ) -> futures::future::BoxFuture<'a, ownhealth_core::Result<HashSet<String>>> {
            self.0.lock().expect("lock").push(ids.len());
            Box::pin(async move { Ok(ids.iter().cloned().collect()) })
        }
    }

    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut c = a.rt.pool.acquire().await?;
    for _ in 0..40 {
        let own = SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(None)
        };
        let src = create_src(&mut c, &own).await?;
        note_by_sam(&a, "one of many", Some(&src)).await?;
    }
    let owner = Principal::session(a.family.user("alex"), a.family.household_id);
    let owner = effective_permission(&mut c, &owner, alex).await?;
    let gate = Counted(Mutex::new(Vec::new()));
    let rows = list_notes(&mut c, &owner, &gate, &NoteListFilter::default()).await?;
    assert_eq!(rows.len(), 40);
    assert_eq!(*gate.0.lock().expect("lock"), [40]);
    Ok(())
}

/// A finding of this profile and a note on it, in a facts file of their own. Returns the note.
async fn noted_finding(a: &App, profile: Uuid, sensitive: bool, adult_onset: bool) -> anyhow::Result<Uuid> {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let mut c = a.rt.pool.acquire().await?;
    let facts = SrcIn {
        profile_id: Some(profile),
        import_ref: Some("synthetic-facts-2.json".into()),
        ..SrcIn::new("genome_facts")
    };
    let file = create_src(&mut c, &facts).await?;
    let src = create_src(&mut c, &facts).await?;
    let dataset: Uuid = sqlx::query_scalar(
        "insert into genome_dataset (profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob, build, \
         owngenome_version, db_versions, src_id) values ($1, 'SYNTH-SAMPLE-2', 'wgs', '1.0', decode('0002', 'hex'), \
         decode('0002', 'hex'), 'GRCh38', '0.1.0', '{}'::jsonb, $2) returning id",
    )
    .bind(profile)
    .bind(&file)
    .fetch_one(&mut *c)
    .await?;
    sqlx::query(
        "insert into genome_finding (profile_id, dataset_id, fact_id, category, gene, evidence, confidence, \
         sensitive, adult_onset, src_id, fact) \
         values ($1, $2, 'f_00000000000000aa', 'risk_marker', 'GENESYNTH', 'E1', 'high', $3, $4, $5, '{}'::jsonb)",
    )
    .bind(profile)
    .bind(dataset)
    .bind(sensitive)
    .bind(adult_onset)
    .bind(&src)
    .execute(&mut *c)
    .await?;
    let own = SrcIn {
        profile_id: Some(profile),
        ..SrcIn::manual(None)
    };
    let own = create_src(&mut c, &own).await?;
    Ok(sqlx::query_scalar(
        "insert into note (profile_id, kind, author_kind, attach_to, body, src_id) \
         values ($1, 'journal', 'person', $2, 'Synthetic note on a finding', $3) returning id",
    )
    .bind(profile)
    .bind(&src)
    .bind(&own)
    .fetch_one(&mut *c)
    .await?)
}

/// What Alex reads of the notes of `slug`: the list, and one note by id, by history and by its source.
async fn reads_of_note(a: &App, slug: &str, note: Option<Uuid>) -> anyhow::Result<Vec<(StatusCode, Value)>> {
    let id = note.unwrap_or_else(Uuid::new_v4);
    let src: Option<String> = sqlx::query_scalar("select src_id from note where id = $1")
        .bind(id)
        .fetch_optional(&a.rt.pool)
        .await?;
    let src = src.unwrap_or_else(|| "src_gone0123".into());
    let notes = format!("/profiles/{slug}/notes");
    let mut read = Vec::new();
    for uri in [
        notes.clone(),
        format!("{notes}?lifecycle=all"),
        format!("{notes}/{id}"),
        format!("{notes}/{id}/history"),
        format!("/sources/{src}"),
    ] {
        read.push(req_as(a, "alex", Method::GET, &uri, None).await?);
    }
    Ok(read)
}

/// A note on a genome finding the app withholds reads like no note at all, also for a person with every
/// right: a minor's adult-onset finding, and a sensitive one with the genome switch off (#624). It is back
/// when the finding shows.
#[tokio::test]
async fn a_note_on_a_withheld_finding_tells_nobody_that_it_exists() -> R {
    let a = app().await?;
    for (slug, sensitive, adult_onset, opens) in [
        (
            "lucia",
            false,
            true,
            "update profile set birth_date = '1990-01-01' where id = $1",
        ),
        (
            "alex",
            true,
            false,
            "update profile set genome_sensitive_ui = true where id = $1",
        ),
    ] {
        let profile = a.family.profile(slug);
        sqlx::query("update profile set genome_sensitive_ui = false where id = $1")
            .bind(profile)
            .execute(&a.rt.pool)
            .await?;
        let without = reads_of_note(&a, slug, None).await?;
        let note = noted_finding(&a, profile, sensitive, adult_onset).await?;
        assert_eq!(reads_of_note(&a, slug, Some(note)).await?, without, "{slug}");
        let uri = format!("/profiles/{slug}/notes/{note}/retract");
        let (s, refused) = req_as(&a, "alex", Method::POST, &uri, Some(json!({"reason": "Synthetic"}))).await?;
        assert_eq!(s, StatusCode::NOT_FOUND, "{slug}: {refused}");

        // withdrawn as well, it is still withheld
        sqlx::query("insert into genome_finding_withdrawal (profile_id, fact_id, reason) values ($1, $2, 'Synthetic')")
            .bind(profile)
            .bind("f_00000000000000aa")
            .execute(&a.rt.pool)
            .await?;
        assert_eq!(reads_of_note(&a, slug, Some(note)).await?, without, "{slug}, withdrawn");

        // the Genome page lists a withdrawn finding it does not withhold, so its note shows
        sqlx::query(opens).bind(profile).execute(&a.rt.pool).await?;
        for state in ["withdrawn", "restored"] {
            let read = reads_of_note(&a, slug, Some(note)).await?;
            assert!(
                read.iter().all(|(s, _)| *s == StatusCode::OK),
                "{slug}, {state}: {read:#?}"
            );
            assert!(read[0].1.to_string().contains(&note.to_string()), "{slug}, {state}");
            sqlx::query("update genome_finding_withdrawal set restored_at = now() where profile_id = $1")
                .bind(profile)
                .execute(&a.rt.pool)
                .await?;
        }
    }
    Ok(())
}

/// A sensitive note typed with an ordinary value hides itself only. The value still shows to a reader
/// without read:sensitive, so its other notes do too, or their absence would tell of the sensitive one
/// (#624). The same holds when the file the value came from is deleted and the value stays.
#[tokio::test]
async fn a_note_shows_with_a_value_whose_typed_note_is_sensitive() -> R {
    let a = app().await?;
    grant_caregiver_without_sensitive(&a).await?;
    sam_reads(&a, &["read:summary", "read:labs"]).await?;
    let typed = json!({"name": "Synthetic noted marker", "value": "42", "unit": "mg/dL", "category": "laboratory",
                       "effective_at": "2026-03-02T08:30:00+01:00", "note": "Synthetic typed note"});
    let (s, value) = req_as(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/manual-observations",
        Some(typed),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{value}");
    let src = value["src"].as_str().context("src")?;
    let mut tx = planting(&a).await?;
    let typed: Uuid = sqlx::query_scalar(
        "update note set sensitivity = '{mental_health}' where attach_to = $1 and src_id = $1 returning id",
    )
    .bind(src)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let other = note_by_sam(&a, "the same value", Some(src)).await?;
    for state in ["as typed", "file deleted"] {
        let (s, values) = req_as(&a, "sam", Method::GET, "/profiles/alex/observations", None).await?;
        assert_eq!(s, StatusCode::OK, "{values}");
        assert!(
            values.to_string().contains("Synthetic noted marker"),
            "{state}: {values}"
        );
        let (s, list) = req_as(&a, "sam", Method::GET, "/profiles/alex/notes", None).await?;
        assert_eq!(s, StatusCode::OK, "{list}");
        let shown = |id: Uuid| list.to_string().contains(&id.to_string());
        assert!(shown(other) && !shown(typed), "{state}: {list}");
        for (id, expected) in [(other, StatusCode::OK), (typed, StatusCode::NOT_FOUND)] {
            let (s, read) = req_as(&a, "sam", Method::GET, &format!("/profiles/alex/notes/{id}"), None).await?;
            assert_eq!(s, expected, "{state}: {read}");
        }
        sqlx::query("update src set document_detached = true where id = $1")
            .bind(src)
            .execute(&a.rt.pool)
            .await?;
    }
    Ok(())
}

/// The one current-state note and the one narrative are about the person. On a record they could be hidden
/// from a writer who may start one, and the conflict would tell that one exists (#624).
#[tokio::test]
async fn a_current_state_note_is_written_on_no_record() -> R {
    let a = app().await?;
    let (_, value, _) = noted_records(&a).await?.swap_remove(0);
    for kind in ["current_state", "profile_narrative"] {
        let mut note = json!({"kind": kind, "body": "Synthetic state", "attach_to": value});
        let uri = "/profiles/alex/notes";
        let (s, refused) = req_as(&a, "alex", Method::POST, uri, Some(note.clone())).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{kind}: {refused}");
        note["attach_to"] = Value::Null;
        let (s, added) = req_as(&a, "alex", Method::POST, uri, Some(note)).await?;
        assert_eq!(s, StatusCode::CREATED, "{kind}: {added}");

        // an edit cannot put it on a record either
        let id = added["id"].as_str().context("note id")?;
        let mut edit = json!({"kind": kind, "body": "Synthetic edit", "reason": "Synthetic", "attach_to": value});
        let (s, refused) = req_as(
            &a,
            "alex",
            Method::POST,
            &format!("{uri}/{id}/correct"),
            Some(edit.clone()),
        )
        .await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{kind}: {refused}");

        // one that has a record from before stays editable, whether or not the edit repeats it
        let mut tx = planting(&a).await?;
        sqlx::query("update note set attach_to = $2 where id = $1::uuid")
            .bind(id)
            .bind(&value)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let mut id = id.to_owned();
        for repeated in [true, false] {
            if !repeated {
                edit["attach_to"] = Value::Null;
            }
            let (s, edited) = req_as(
                &a,
                "alex",
                Method::POST,
                &format!("{uri}/{id}/correct"),
                Some(edit.clone()),
            )
            .await?;
            assert_eq!(s, StatusCode::CREATED, "{kind}, {repeated}: {edited}");
            id = edited["id"].as_str().context("note id")?.to_owned();
            let on: Option<String> = sqlx::query_scalar("select attach_to from note where id = $1::uuid")
                .bind(&id)
                .fetch_one(&a.rt.pool)
                .await?;
            assert_eq!(on.as_ref(), Some(&value), "{kind}, {repeated}");
        }
    }
    Ok(())
}
