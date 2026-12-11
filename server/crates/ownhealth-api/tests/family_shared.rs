//! Shared ancestors for a person with a mouse: who may edit, which profiles show the relative, where
//! each fact comes from, the claims on it and its change history (`routes::family_shared`, migration
//! 1530). Each test runs on its own throwaway database as a browser session. Names are invented.

use axum::body::Body;
use http::{Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

struct App {
    db: TestDb,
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
        db,
        _dir: dir,
        rt,
        family,
    })
}

async fn send(a: &App, who: &str, method: &str, uri: &str, body: Option<Value>) -> anyhow::Result<(StatusCode, Value)> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user(who), None, None, "passkey").await?;
    drop(c);
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("{COOKIE}={secret}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

/// A file staged by Alex on Alex's profile, ready to attach to a shared relative.
async fn staged_file(a: &App, name: &str) -> anyhow::Result<Uuid> {
    use ownhealth_core::blobs::BlobOwner;
    let id = Uuid::new_v4();
    let bytes = format!("Fictional parish register page {name}");
    let sha = a.rt.blobs.put_bytes(BlobOwner::Pending(id), bytes.as_bytes())?;
    sqlx::query(
        "insert into family_ancestor_document
            (id, staged_profile_id, uploaded_by, blob_sha256, filename, mime, size_bytes)
         values ($1, $2, $3, decode($4, 'hex'), $5, 'application/octet-stream', $6)",
    )
    .bind(id)
    .bind(a.family.profile("alex"))
    .bind(a.family.user("alex"))
    .bind(&sha)
    .bind(name)
    .bind(bytes.len() as i64)
    .execute(&a.db.pool)
    .await?;
    Ok(id)
}

/// Alex creates a shared great-grandfather born in March 1879 (month only) with one file.
async fn grandfather(a: &App, file: Uuid) -> anyhow::Result<String> {
    let (status, row) = send(
        a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({
            "relationship": "GGRFTH", "shared": true, "deceased": true, "display_name": "Ansel Valegrove",
            "born_date": "1879-03", "death_date": "1948", "notes": "From the parish register.",
            "attach_document_ids": [file],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    Ok(row["id"].as_str().expect("link id").to_string())
}

fn field<'v>(detail: &'v Value, name: &str) -> &'v Value {
    detail["fields"]
        .as_array()
        .and_then(|f| f.iter().find(|x| x["field"] == name))
        .unwrap_or(&Value::Null)
}

#[tokio::test]
async fn a_shared_relative_shows_who_may_edit_who_sees_it_and_where_each_fact_comes_from() -> R {
    let a = app().await?;
    let file = staged_file(&a, "register-1879.pdf").await?;
    let id = grandfather(&a, file).await?;

    let (status, d) = send(&a, "alex", "GET", &format!("/profiles/alex/family/{id}/shared"), None).await?;
    assert_eq!(status, StatusCode::OK, "{d}");
    assert_eq!(d["can_edit"], true);
    assert_eq!(d["creator"], true);
    assert_eq!(
        d["editors"],
        json!([{"name": "Alex Rivera", "creator": true, "you": true}])
    );
    // the date keeps the precision it was given: a month, no invented day
    assert_eq!(
        field(&d, "born")["value"],
        json!({"date": "1879-03", "precision": "month", "year": 1879})
    );
    assert_eq!(field(&d, "born")["from"], "person");
    assert_eq!(field(&d, "notes")["value"], "From the parish register.");
    assert_eq!(d["documents"][0]["filename"], "register-1879.pdf");
    assert_eq!(d["descendants"][0]["this_profile"], true);
    let choices: Vec<&str> = d["link_choices"]
        .as_array()
        .expect("choices")
        .iter()
        .filter_map(|c| c["slug"].as_str())
        .collect();
    assert_eq!(choices, ["sam"], "only profiles with a login, never this one");
    let history = &d["history"]["items"];
    assert_eq!(history.as_array().map(Vec::len), Some(1), "{history}");
    assert_eq!(history[0]["by"], "Alex Rivera");
    assert_eq!(history[0]["you"], true);
    assert!(
        history[0]["ops"]
            .as_array()
            .expect("ops")
            .iter()
            .any(|op| op["field"] == "born" && op["op"] == "set")
    );

    // link Sam: Sam sees the relative and who edits it, and may not edit yet
    let (status, reply) = send(
        &a,
        "alex",
        "POST",
        &format!("/profiles/alex/family/{id}/descendants"),
        Some(json!({"profile": "sam", "relationship": "PGRFTH"})),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{reply}");
    let (_, fam) = send(&a, "sam", "GET", "/profiles/sam/family", None).await?;
    let sam_link = fam["items"][0]["id"].as_str().expect("sam link").to_string();
    let sam_uri = format!("/profiles/sam/family/{sam_link}/shared");
    let (status, d) = send(&a, "sam", "GET", &sam_uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{d}");
    assert_eq!(d["can_edit"], false);
    assert_eq!(d["creator"], false);
    assert_eq!(d["link_choices"], json!([]), "only an editor links");
    assert_eq!(
        d["editors"],
        json!([{"name": "Alex Rivera", "creator": true, "you": false}])
    );

    // only the creator decides who else edits
    let editors = format!("/profiles/sam/family/{sam_link}/editors");
    let (status, _) = send(
        &a,
        "sam",
        "PUT",
        &editors,
        Some(json!({"profile": "sam", "editor": true})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let alex_editors = format!("/profiles/alex/family/{id}/editors");
    let (status, reply) = send(
        &a,
        "alex",
        "PUT",
        &alex_editors,
        Some(json!({"profile": "sam", "editor": true})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (_, d) = send(&a, "sam", "GET", &sam_uri, None).await?;
    assert_eq!(d["can_edit"], true);
    let names: Vec<&str> = d["editors"]
        .as_array()
        .expect("editors")
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert_eq!(names, ["Alex Rivera", "Sam Rivera"]);
    // a profile with no login of its own cannot be made an editor; the error names the field
    let (status, reply) = send(
        &a,
        "alex",
        "PUT",
        &alex_editors,
        Some(json!({"profile": "lucia", "editor": true})),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert!(
        reply["detail"]["message"]
            .as_str()
            .unwrap_or_default()
            .starts_with("profile:"),
        "{reply}"
    );
    // and taken back
    let (status, _) = send(
        &a,
        "alex",
        "PUT",
        &alex_editors,
        Some(json!({"profile": "sam", "editor": false})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(send(&a, "sam", "GET", &sam_uri, None).await?.1["can_edit"], false);

    // a local relative has no shared view, and an unknown id is unknown
    let (status, local) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "MTH", "deceased": false})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{local}");
    let local_id = local["id"].as_str().expect("local id");
    let uri = format!("/profiles/alex/family/{local_id}/shared");
    assert_eq!(send(&a, "alex", "GET", &uri, None).await?.0, StatusCode::NOT_FOUND);
    let uri = format!("/profiles/alex/family/{}/shared", Uuid::new_v4());
    assert_eq!(send(&a, "alex", "GET", &uri, None).await?.0, StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn claims_say_how_a_fact_stands_and_a_hidden_file_hides_its_claim() -> R {
    let a = app().await?;
    let file = staged_file(&a, "register-1879.pdf").await?;
    let id = grandfather(&a, file).await?;
    let claims = format!("/profiles/alex/family/{id}/claims");
    let detail = format!("/profiles/alex/family/{id}/shared");

    let (status, documented) = send(
        &a,
        "alex",
        "POST",
        &claims,
        Some(json!({"field": "born", "assertion": "documented", "document_id": file})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{documented}");
    let (status, disputed) = send(
        &a,
        "alex",
        "POST",
        &claims,
        Some(json!({"field": "born", "assertion": "disputed", "note": "A letter gives 1880."})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{disputed}");
    // the same claim again adds nothing
    let (_, again) = send(
        &a,
        "alex",
        "POST",
        &claims,
        Some(json!({"field": "born", "assertion": "disputed", "note": "Again."})),
    )
    .await?;
    assert_eq!(again["id"], disputed["id"]);

    let (_, d) = send(&a, "alex", "GET", &detail, None).await?;
    let born = field(&d, "born");
    let states: Vec<&str> = born["claims"]
        .as_array()
        .expect("claims")
        .iter()
        .filter_map(|c| c["assertion"].as_str())
        .collect();
    assert_eq!(states, ["documented", "disputed"], "both stand side by side");
    assert_eq!(born["claims"][0]["filename"], "register-1879.pdf");
    assert_eq!(born["claims"][1]["note"], "A letter gives 1880.");
    assert_eq!(born["claims"][1]["added_by_name"], "Alex Rivera");

    // errors name the field and what it allows
    for (body, starts) in [
        (json!({"field": "born", "assertion": "maybe"}), "assertion:"),
        (json!({"field": "eye_colour", "assertion": "reported"}), "field:"),
        (json!({"field": "death", "assertion": "documented"}), "document:"),
        (json!({"field": "death_place", "assertion": "reported"}), "field:"),
    ] {
        let (status, reply) = send(&a, "alex", "POST", &claims, Some(body.clone())).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body} {reply}");
        let message = reply["detail"]["message"].as_str().unwrap_or_default();
        assert!(message.starts_with(starts), "{body}: {message}");
    }
    // another relative's file or no file at all is unknown
    let (status, _) = send(
        &a,
        "alex",
        "POST",
        &claims,
        Some(json!({"field": "born", "assertion": "documented", "document_id": Uuid::new_v4()})),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Sam, linked but no editor, reads the claims and may not add one
    send(
        &a,
        "alex",
        "POST",
        &format!("/profiles/alex/family/{id}/descendants"),
        Some(json!({"profile": "sam", "relationship": "PGRFTH"})),
    )
    .await?;
    let (_, fam) = send(&a, "sam", "GET", "/profiles/sam/family", None).await?;
    let sam_link = fam["items"][0]["id"].as_str().expect("sam link").to_string();
    let (_, d) = send(
        &a,
        "sam",
        "GET",
        &format!("/profiles/sam/family/{sam_link}/shared"),
        None,
    )
    .await?;
    assert_eq!(field(&d, "born")["claims"].as_array().map(Vec::len), Some(2));
    let (status, _) = send(
        &a,
        "sam",
        "POST",
        &format!("/profiles/sam/family/{sam_link}/claims"),
        Some(json!({"field": "born", "assertion": "reported"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // a revoked file takes its claim out of sight: no name, no count
    sqlx::query("update family_ancestor_document set revoked_at = now() where id = $1")
        .bind(file)
        .execute(&a.db.pool)
        .await?;
    let (_, d) = send(&a, "alex", "GET", &detail, None).await?;
    let states: Vec<&str> = field(&d, "born")["claims"]
        .as_array()
        .expect("claims")
        .iter()
        .filter_map(|c| c["assertion"].as_str())
        .collect();
    assert_eq!(states, ["disputed"]);
    assert!(!d.to_string().contains("register-1879.pdf"), "{d}");

    // withdraw, once
    let claim = disputed["id"].as_str().expect("claim id");
    let uri = format!("{claims}/{claim}");
    let (status, reply) = send(&a, "alex", "DELETE", &uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(send(&a, "alex", "DELETE", &uri, None).await?.0, StatusCode::NOT_FOUND);
    let (_, d) = send(&a, "alex", "GET", &detail, None).await?;
    assert_eq!(field(&d, "born")["claims"], json!([]));
    Ok(())
}

#[tokio::test]
async fn a_claim_row_never_changes_and_every_write_moves_the_history_head() -> R {
    let a = app().await?;
    let file = staged_file(&a, "register-1879.pdf").await?;
    let id = grandfather(&a, file).await?;
    let head = || async {
        sqlx::query_scalar::<_, i64>("select version from family_history_head where household_id = $1")
            .bind(a.family.household_id)
            .fetch_one(&a.db.pool)
            .await
    };
    let before = head().await?;
    let (_, made) = send(
        &a,
        "alex",
        "POST",
        &format!("/profiles/alex/family/{id}/claims"),
        Some(json!({"field": "death", "assertion": "reported"})),
    )
    .await?;
    let claim: Uuid = made["id"].as_str().expect("claim").parse()?;
    let added = head().await?;
    assert!(added > before);
    let row: (i64, Option<i64>) = sqlx::query_as("select added_in, withdrawn_in from family_claim where id = $1")
        .bind(claim)
        .fetch_one(&a.db.pool)
        .await?;
    assert_eq!(row, (added, None));
    let changed = sqlx::query("update family_claim set assertion = 'disputed' where id = $1")
        .bind(claim)
        .execute(&a.db.pool)
        .await;
    assert!(changed.is_err(), "an assertion never changes in place");
    send(
        &a,
        "alex",
        "DELETE",
        &format!("/profiles/alex/family/{id}/claims/{claim}"),
        None,
    )
    .await?;
    let withdrawn = head().await?;
    assert!(withdrawn > added);
    let again = sqlx::query("update family_claim set withdrawn_at = now() where id = $1")
        .bind(claim)
        .execute(&a.db.pool)
        .await;
    assert!(again.is_err(), "a claim is withdrawn once");
    Ok(())
}
