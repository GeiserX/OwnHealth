//! A push feed that went silent, over REST: the interval a manager sets on it, and what the wearables
//! summary says of it to a reader who may open the wearables. Synthetic data.

#[path = "auth_support.rs"]
mod support;

use axum::http::{Method, StatusCode};
use chrono::{DateTime, Duration, SubsecRound, Utc};
use serde_json::{Value, json};
use support::{Client, Env};
use uuid::Uuid;

type R = anyhow::Result<()>;

/// Alex's phone with an interval of 36 hours, added through the API and dated `hours` back.
async fn feed(env: &Env, alex: &mut Client, hours: i64) -> anyhow::Result<(Uuid, DateTime<Utc>)> {
    let r = alex
        .post(
            "/api/inboxes",
            &json!({"kind": "health_auto_export", "label": "iPhone de Alex", "profile_id": env.profile("alex"),
                    "config": {"expected_hours": 36}}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let id = Uuid::parse_str(r.json["id"].as_str().unwrap_or_default())?;
    let since = Utc::now().trunc_subsecs(0) - Duration::hours(hours);
    sqlx::query("update source set created_at = $2 where id = $1")
        .bind(id)
        .bind(since)
        .execute(env.pool())
        .await?;
    Ok((id, since))
}

/// One finished push `hours` ago that stored `new` readings.
async fn push(env: &Env, id: Uuid, hours: i64, new: i32) -> anyhow::Result<DateTime<Utc>> {
    let at = Utc::now().trunc_subsecs(0) - Duration::hours(hours);
    sqlx::query(
        "insert into source_run (source_id, trigger, started_at, finished_at, status, items_seen, items_new) \
         values ($1, 'push', $2, $2, 'ok', $3, $3)",
    )
    .bind(id)
    .bind(at)
    .bind(new)
    .execute(env.pool())
    .await?;
    Ok(at)
}

async fn patch(c: &mut Client, id: Uuid, body: Value) -> anyhow::Result<support::Resp> {
    c.send(Method::PATCH, &format!("/api/inboxes/{id}"), Some(&body), &[])
        .await
}

async fn config(env: &Env, id: Uuid) -> anyhow::Result<Value> {
    Ok(sqlx::query_scalar("select config from source where id = $1")
        .bind(id)
        .fetch_one(env.pool())
        .await?)
}

async fn summary(c: &mut Client, query: &str) -> anyhow::Result<Value> {
    let r = c.get(&format!("/api/profiles/alex/wearables/summary{query}")).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    Ok(r.json)
}

/// When the silent feeds of an answer last brought readings; empty when it names none.
fn since(body: &Value) -> Vec<DateTime<Utc>> {
    body["no_new_readings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["since"].as_str()?.parse().ok())
        .collect()
}

#[tokio::test]
async fn an_expected_interval_is_checked_before_it_is_stored() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (id, _) = feed(&env, &mut alex, 1).await?;
    let r = patch(&mut alex, id, json!({"config": {"expected_hours": 12}})).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["config"], json!({"expected_hours": 12}));

    for bad in [json!(5), json!(721), json!(12.5), json!("12"), json!(true)] {
        let r = patch(&mut alex, id, json!({"config": {"expected_hours": bad}})).await?;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {}", r.json);
        assert!(
            String::from_utf8_lossy(&r.bytes).contains("from 6 to 720"),
            "{bad}: {}",
            r.json
        );
        assert_eq!(config(&env, id).await?, json!({"expected_hours": 12}), "{bad}");
        let r = alex
            .post(
                "/api/inboxes",
                &json!({"kind": "health_auto_export", "label": "Otro", "profile_id": env.profile("alex"),
                        "config": {"expected_hours": bad}}),
            )
            .await?;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {}", r.json);
    }
    assert_eq!(env.scalar_i64("select count(*) from source").await?, 1);

    // null: nobody asks to be told
    let r = patch(&mut alex, id, json!({"config": {"expected_hours": null}})).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);

    // Sam reads Alex's summary and does not manage the profile
    let mut sam = env.as_user(env.user("sam")).await?;
    let r = patch(&mut sam, id, json!({"config": {"expected_hours": 48}})).await?;
    assert!(
        matches!(r.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "{} {}",
        r.status,
        r.json
    );
    assert_eq!(config(&env, id).await?, json!({"expected_hours": null}));
    Ok(())
}

/// The summary says since when no new readings arrived. A push that brought none does not count as
/// readings, a feed inside its interval or switched off is not named, and an answer about earlier days
/// does not name a silence that began after them.
#[tokio::test]
async fn the_summary_says_since_when_no_readings_arrived() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (id, _) = feed(&env, &mut alex, 30 * 24).await?;
    let last = push(&env, id, 72, 40).await?;
    push(&env, id, 1, 0).await?;

    let body = summary(&mut alex, "").await?;
    assert_eq!(since(&body), [last], "{body}");
    assert_eq!(
        (&body["no_new_readings"][0]["kind"], &body["no_new_readings"][0]["name"]),
        (&json!("health_auto_export"), &json!("Health Auto Export"))
    );
    assert_eq!(
        body["metrics"],
        json!([]),
        "missing readings are not turned into values: {body}"
    );

    let before = (last - Duration::days(5)).date_naive();
    let body = summary(&mut alex, &format!("?as_of={before}")).await?;
    assert!(body.get("no_new_readings").is_none(), "{body}");

    // a longer interval of its own
    let r = patch(&mut alex, id, json!({"config": {"expected_hours": 168}})).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let body = summary(&mut alex, "").await?;
    assert!(body.get("no_new_readings").is_none(), "{body}");
    // no interval: nobody asked to be told
    let r = patch(&mut alex, id, json!({"config": {}})).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let body = summary(&mut alex, "").await?;
    assert!(body.get("no_new_readings").is_none(), "{body}");
    let r = patch(&mut alex, id, json!({"config": {"expected_hours": 36}})).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(since(&summary(&mut alex, "").await?), [last]);

    // paused, then switched back on: the interval starts again
    for enabled in [false, true] {
        let r = patch(&mut alex, id, json!({"enabled": enabled})).await?;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        let body = summary(&mut alex, "").await?;
        assert!(body.get("no_new_readings").is_none(), "enabled {enabled}: {body}");
    }
    Ok(())
}

/// Fresh readings clear it at the next read.
#[tokio::test]
async fn new_readings_clear_the_line() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (id, added) = feed(&env, &mut alex, 72).await?;
    // a feed that never sent anything counts from when it was added
    assert_eq!(since(&summary(&mut alex, "").await?), [added]);
    push(&env, id, 0, 3).await?;
    let body = summary(&mut alex, "").await?;
    assert!(body.get("no_new_readings").is_none(), "{body}");
    Ok(())
}

/// Sam reads the line with `read:wearables` on Alex's profile, and nothing of the feed without it.
#[tokio::test]
async fn only_a_reader_of_the_wearables_is_told() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (_, added) = feed(&env, &mut alex, 72).await?;
    for (categories, told) in [
        (["read:summary", "read:wearables"], true),
        (["read:summary", "read:labs"], false),
    ] {
        sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
            .bind(env.user("sam"))
            .bind(env.profile("alex"))
            .bind(categories.iter().map(|c| c.to_string()).collect::<Vec<_>>())
            .execute(env.pool())
            .await?;
        let mut sam = env.as_user(env.user("sam")).await?;
        let r = sam.get("/api/profiles/alex/wearables/summary").await?;
        let health = sam.get("/api/inboxes/health").await?;
        assert_eq!(health.status, StatusCode::OK, "{}", health.json);
        let listed = String::from_utf8_lossy(&health.bytes).contains("health_auto_export");
        assert_eq!(listed, told, "{categories:?}: {}", health.json);
        if told {
            assert_eq!(r.status, StatusCode::OK, "{}", r.json);
            assert_eq!(since(&r.json), [added], "{}", r.json);
        } else {
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);
            assert!(
                !String::from_utf8_lossy(&r.bytes).contains("Health Auto Export"),
                "{}",
                r.json
            );
        }
    }
    Ok(())
}

/// Alex manages Lucía's profile and does not read her wearables: the notice of her silent feed is listed and
/// counted, and it opens.
#[tokio::test]
async fn a_manager_without_the_wearables_sees_the_notice_that_is_counted() -> R {
    let env = Env::new(true).await?;
    let lucia = env.profile("lucia");
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(env.user("alex"))
        .bind(lucia)
        .bind(vec!["read:summary", "read:labs"])
        .execute(env.pool())
        .await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex.get("/api/profiles/lucia/wearables/summary").await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);
    let before = alex.get("/api/review?profile=lucia").await?;
    assert_eq!(before.status, StatusCode::OK, "{}", before.json);

    let notice: Uuid = sqlx::query_scalar(
        "with feed as (insert into source (household_id, profile_id, kind, label, config) \
         select household_id, id, 'health_auto_export', 'iPhone', '{\"expected_hours\": 36}'::jsonb \
         from profile where id = $1 \
         returning id, household_id, profile_id) \
         insert into review_item (household_id, profile_id, kind, ref_table, ref_id, payload) \
         select household_id, profile_id, 'source_gap', 'source', id, $2 from feed returning id",
    )
    .bind(lucia)
    .bind(json!({"feed": "health_auto_export", "message": {"en": "No new readings have arrived from Health Auto Export."}}))
    .fetch_one(env.pool())
    .await?;

    let list = alex.get("/api/review?profile=lucia").await?;
    assert_eq!(list.status, StatusCode::OK, "{}", list.json);
    let listed = list.json["items"].as_array().into_iter().flatten();
    assert_eq!(listed.filter(|i| i["id"] == json!(notice)).count(), 1, "{}", list.json);
    assert_eq!(
        list.json["open"].as_i64(),
        before.json["open"].as_i64().map(|open| open + 1),
        "{}",
        list.json
    );
    let one = alex.get(&format!("/api/review/{notice}")).await?;
    assert_eq!(one.status, StatusCode::OK, "{}", one.json);
    Ok(())
}
