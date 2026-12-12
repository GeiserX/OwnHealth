//! v0.2 foundation: the push inboxes authenticate with their source token before anything else, and
//! the session routes answer only a caller they have resolved.

#[path = "auth_support.rs"]
mod support;

use axum::http::{Method, StatusCode};
use ownhealth_core::sources::{self, NewSource, SourcePatch};
use serde_json::json;
use support::Env;

type R = anyhow::Result<()>;

#[tokio::test]
async fn push_routes_take_a_source_token_and_nothing_else() -> R {
    let env = Env::new(true).await?;
    let mut conn = env.pool().acquire().await?;
    let id = sources::create_source(
        &mut conn,
        &NewSource {
            profile_id: Some(env.profile("alex")),
            ..NewSource::new(env.fam().household_id, "health_auto_export", "iPhone de Alex")
        },
    )
    .await?;
    let token = sources::issue_token(&mut conn, id).await?;
    let mut c = env.anon();
    let body = json!({"data": {"metrics": []}});
    let bearer = format!("Bearer {token}");
    let push = "/api/ingest/health-auto-export";

    let r = c
        .send(Method::POST, push, Some(&body), &[("authorization", &bearer)])
        .await?;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json["seen"], 0);
    let r = c
        .send(
            Method::POST,
            "/api/ingest/paperless",
            Some(&body),
            &[("x-ownhealth-secret", &token)],
        )
        .await?;
    // lane B: the Paperless route takes only a Paperless source's token
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "wrong_source"));

    let mut wrong = token.clone();
    wrong.pop();
    wrong.push(if token.ends_with('A') { 'B' } else { 'A' });
    for headers in [
        vec![],
        vec![("authorization", format!("Bearer {wrong}"))],
        vec![("authorization", "Bearer oh_pat_abcdefgh_x".to_string())],
        vec![("authorization", token.clone())],
    ] {
        let h: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let r = c.send(Method::POST, push, Some(&body), &h).await?;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{headers:?}");
    }

    // a disabled source's token stops working
    sources::update_source(
        &mut conn,
        id,
        &SourcePatch {
            enabled: Some(false),
            ..SourcePatch::default()
        },
    )
    .await?;
    let r = c
        .send(Method::POST, push, Some(&body), &[("authorization", &bearer)])
        .await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn session_routes_answer_only_after_the_login() -> R {
    let env = Env::new(true).await?;
    for path in ["/api/inboxes", "/api/profiles/alex/cgm/summary"] {
        let r = env.anon().get(path).await?;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let mut c = env.as_user(env.user("alex")).await?;
    let r = c.get("/api/inboxes").await?;
    assert_eq!(r.status, StatusCode::OK);
    let r = c.get("/api/profiles/alex/cgm/summary").await?;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json["valid"], false);
    let r = c.get("/api/profiles/carmen/cgm/summary").await?;
    assert!(
        matches!(r.status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
        "{}",
        r.status
    );
    Ok(())
}

/// Deleting a phone inbox lets its push bodies go: their rows would leave with it and nothing would
/// name the files any more, so their removal is queued before it goes.
#[tokio::test]
async fn deleting_a_push_inbox_removes_its_push_bodies() -> R {
    ownhealth_auth::household::register();
    let env = Env::new(true).await?;
    let mut conn = env.pool().acquire().await?;
    let id = sources::create_source(
        &mut conn,
        &NewSource {
            profile_id: Some(env.profile("alex")),
            ..NewSource::new(env.fam().household_id, "health_auto_export", "iPhone de Alex")
        },
    )
    .await?;
    let token = sources::issue_token(&mut conn, id).await?;
    drop(conn);
    let bearer = format!("Bearer {token}");
    let body = json!({"data": {"metrics": [{"name": "step_count", "units": "count",
        "data": [{"date": "2026-11-02 08:00:00 +0100", "qty": 120}]}]}});
    let r = env
        .anon()
        .send(
            Method::POST,
            "/api/ingest/health-auto-export",
            Some(&body),
            &[("authorization", &bearer)],
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from source_item where source_id = $1")
        .bind(id)
        .fetch_one(env.pool())
        .await?;
    let owner = ownhealth_core::blobs::BlobOwner::Profile(env.profile("alex"));
    assert!(env.rt.blobs.exists(owner, &sha));
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex.delete(&format!("/api/inboxes/{id}")).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let kinds = [ownhealth_core::blobs::REMOVE_UPLOAD_JOB.to_string()];
    ownhealth_core::jobs::drain(&env.rt.job_context(), "core", 10, Some(&kinds)).await?;
    assert!(
        !env.rt.blobs.exists(owner, &sha),
        "the deleted inbox's push body stayed"
    );
    // the steps it brought stay
    let steps: i64 = sqlx::query_scalar("select count(*) from wearable_sample where profile_id = $1")
        .bind(env.profile("alex"))
        .fetch_one(env.pool())
        .await?;
    assert_eq!(steps, 1);
    Ok(())
}
