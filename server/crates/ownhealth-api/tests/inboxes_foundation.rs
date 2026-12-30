//! v0.2 foundation: the push inboxes authenticate with their source token before anything else, and
//! the session routes answer only a caller they have resolved.

#[path = "auth_support.rs"]
mod support;

use axum::http::{Method, StatusCode};
use ownhealth_core::lock_set;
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

#[tokio::test]
async fn a_push_holds_one_pool_connection_and_its_receipt_names_what_was_lost() -> R {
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
    // a pool of one connection: the push must not wait for a second one while it holds the first
    let small = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect(&env.db.url)
        .await?;
    let mut c = env.anon_on(small);
    let bearer = format!("Bearer {token}");
    let push = "/api/ingest/health-auto-export";
    let body = json!({"data": {"metrics": [
        {"name": "step_count", "units": "count", "data": [{"date": "2026-11-02 10:00:00 +0100", "qty": 321}]},
        {"name": "weight_body_mass", "units": "stone", "data": [{"date": "2026-11-02 07:00:00 +0100", "qty": 11}]}
    ]}});
    let r = c
        .send(Method::POST, push, Some(&body), &[("authorization", &bearer)])
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!((r.json["seen"].clone(), r.json["new"].clone()), (json!(2), json!(1)));
    assert_eq!(
        r.json["problems"],
        json!([{"code": "points_skipped", "message": "unit:weight_body_mass x1"}])
    );
    // a refused push, through the same single connection, still records its run
    let r = c
        .send(
            Method::POST,
            push,
            Some(&json!({"data": {"metrics": {}}})),
            &[("authorization", &bearer)],
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.json);
    let runs: Vec<String> = sqlx::query_scalar("select status from source_run where source_id = $1 order by id")
        .bind(id)
        .fetch_all(env.pool())
        .await?;
    assert_eq!(runs, ["partial", "error"]);
    Ok(())
}

/// An inbox deleted while its push waits for a lock takes the push's run with it by cascade. The push
/// answers not found, as the import does, and not a server fault from a run it can no longer finish.
#[tokio::test]
async fn a_push_whose_inbox_goes_while_it_waits_answers_not_found() -> R {
    let env = Env::new(true).await?;
    let alex = env.profile("alex");
    let mut conn = env.pool().acquire().await?;
    let id = sources::create_source(
        &mut conn,
        &NewSource {
            profile_id: Some(alex),
            ..NewSource::new(env.fam().household_id, "health_auto_export", "iPhone de Alex")
        },
    )
    .await?;
    let token = sources::issue_token(&mut conn, id).await?;
    drop(conn);
    let body = json!({"data": {"metrics": []}});
    let sha: String = sqlx::query_scalar("select encode(sha256($1), 'hex')")
        .bind(serde_json::to_vec(&body)?)
        .fetch_one(env.pool())
        .await?;
    // the push's body, held as an upload of the same bytes holds it
    let mut gate = env.pool().begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    lock_set::lock_blob(&mut gate, alex, &sha, lock_set::BlobMode::Exclusive).await?;
    let key = lock_set::blob_lock_key(alex, &sha);
    let bearer = format!("Bearer {token}");
    let headers = [("authorization", bearer.as_str())];
    let mut c = env.anon();
    let pushing = c.send(Method::POST, "/api/ingest/health-auto-export", Some(&body), &headers);
    let deleting = async {
        let deleted = async {
            let mut waited = false;
            for _ in 0..1000 {
                waited = sqlx::query_scalar(
                    "select exists (select 1 from pg_locks l
                     where l.database = (select oid from pg_database where datname = current_database())
                     and l.locktype = 'advisory' and not l.granted and l.objsubid = 1
                     and ((l.classid::bigint << 32) | l.objid::bigint) = hashtextextended($2, 0)
                     and $1 = any(pg_blocking_pids(l.pid)))",
                )
                .bind(gate_pid)
                .bind(&key)
                .fetch_one(env.pool())
                .await?;
                if waited {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
            anyhow::ensure!(waited, "no push waited for the file lock {key}");
            let runs: i64 = sqlx::query_scalar("select count(*) from source_run where source_id = $1")
                .bind(id)
                .fetch_one(env.pool())
                .await?;
            anyhow::ensure!(runs == 1, "the push began {runs} runs, not 1");
            sqlx::query("delete from source where id = $1")
                .bind(id)
                .execute(env.pool())
                .await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        // the gate goes whatever the delete answered, so a failed step never leaves the push waiting
        gate.rollback().await?;
        deleted
    };
    let (pushed, deleted) = tokio::join!(pushing, deleting);
    deleted?;
    let r = pushed?;
    assert_eq!((r.status, r.code()), (StatusCode::NOT_FOUND, "unknown"), "{}", r.json);
    Ok(())
}

/// A push that is not Health Auto Export JSON gets the same refusal each time and leaves no file: the
/// route queues the removal after the push rolled back, through the one connection it holds.
#[tokio::test]
async fn a_push_that_does_not_parse_answers_the_same_twice_and_leaves_no_file() -> R {
    use ownhealth_core::blobs::{BlobOwner, REMOVE_UPLOAD_JOB, sha256_of};
    let env = Env::new(true).await?;
    ownhealth_auth::household::register();
    let alex = env.profile("alex");
    let mut conn = env.pool().acquire().await?;
    let id = sources::create_source(
        &mut conn,
        &NewSource {
            profile_id: Some(alex),
            ..NewSource::new(env.fam().household_id, "health_auto_export", "iPhone de Alex")
        },
    )
    .await?;
    let token = sources::issue_token(&mut conn, id).await?;
    drop(conn);
    let small = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect(&env.db.url)
        .await?;
    let mut c = env.anon_on(small);
    let bearer = format!("Bearer {token}");
    let body = json!({"data": {"metrics": {}}});
    let sha = sha256_of(&serde_json::to_vec(&body)?);
    let mut answers = Vec::new();
    for time in ["first", "second"] {
        let r = c
            .send(
                Method::POST,
                "/api/ingest/health-auto-export",
                Some(&body),
                &[("authorization", &bearer)],
            )
            .await?;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.json);
        answers.push(r.json);
        let kinds = [REMOVE_UPLOAD_JOB.to_string()];
        let ran = ownhealth_core::jobs::drain(&env.rt.job_context(), "core", 5, Some(&kinds)).await?;
        assert!(
            !env.rt.blobs.exists(BlobOwner::Profile(alex), &sha),
            "the {time} push that does not parse left its file"
        );
        assert_eq!(ran, 1, "the {time} push queued its removal");
    }
    assert_eq!(answers[0], answers[1]);
    let runs: Vec<(String, Option<String>)> =
        sqlx::query_as("select status, error from source_run where source_id = $1 order by id")
            .bind(id)
            .fetch_all(env.pool())
            .await?;
    let refused = (
        "error".to_string(),
        Some("not Health Auto Export JSON: \"data.metrics\" must be a list".to_string()),
    );
    assert_eq!(runs, [refused.clone(), refused]);
    Ok(())
}
