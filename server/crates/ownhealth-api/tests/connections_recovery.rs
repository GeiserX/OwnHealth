//! What `GET /api/inboxes/health` says about the period each connection has read (`recovery`): the
//! account, a sync that waits or runs, the period covered, and what came before it. A period nothing
//! shows as read is null, never complete. Synthetic data only (the Rivera family).

#[path = "auth_support.rs"]
mod support;

use axum::http::StatusCode;
use chrono::{DateTime, Duration, SubsecRound, Utc};
use serde_json::{Value, json};
use support::{Client, Env};
use uuid::Uuid;

type R = anyhow::Result<()>;

/// A connection of Alex's, made with its cursor as a poll would leave it.
async fn connection(env: &Env, kind: &str, cursor: Option<Value>) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "insert into source (household_id, profile_id, kind, label, config, poll_seconds, cursor) \
         select household_id, id, $2, 'LabNorte', '{}', 900, $3 from profile where id = $1 returning id",
    )
    .bind(env.profile("alex"))
    .bind(kind)
    .bind(cursor)
    .fetch_one(env.pool())
    .await?)
}

async fn run(env: &Env, source: Uuid, status: &str, at: DateTime<Utc>, skipped: Value) -> R {
    sqlx::query(
        "insert into source_run (source_id, trigger, started_at, finished_at, status, skipped) \
         values ($1, 'poll', $2::timestamptz, $2::timestamptz + interval '1 minute', $3, $4)",
    )
    .bind(source)
    .bind(at)
    .bind(status)
    .bind(skipped)
    .execute(env.pool())
    .await?;
    Ok(())
}

async fn row(c: &mut Client, id: Uuid) -> anyhow::Result<Value> {
    let r = c.get("/api/inboxes/health").await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    Ok(r.json
        .as_array()
        .and_then(|a| a.iter().find(|s| s["id"] == id.to_string().as_str()).cloned())
        .unwrap_or(Value::Null))
}

fn at(v: &Value) -> Option<DateTime<Utc>> {
    v.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
}

/// Postgres keeps microseconds.
fn now() -> DateTime<Utc> {
    Utc::now().trunc_subsecs(6)
}

/// A record server has no interval: a sync that ended ok read everything it held when that sync began.
/// A later sync that was partial, failed or brought nothing back moves nothing.
#[tokio::test]
async fn a_record_is_covered_up_to_the_last_sync_that_read_all_of_it() -> R {
    let env = Env::new(true).await?;
    let mut a = env.as_user(env.user("alex")).await?;
    for kind in ["smart", "bluebutton"] {
        let id = connection(&env, kind, None).await?;
        let never = row(&mut a, id).await?["recovery"].clone();
        assert_eq!(never["running"], false, "{never}");
        assert_eq!(never["feeds"][0]["connected"], true, "{never}");
        assert!(never["feeds"][0]["covered_to"].is_null(), "{never}");
        assert_eq!(never["feeds"][0]["earlier"], "unknown", "{never}");

        // connected, and synced since, but never in full: still not known
        run(&env, id, "partial", now() - Duration::days(6), json!({})).await?;
        let partial = row(&mut a, id).await?["recovery"].clone();
        assert!(partial["feeds"][0]["covered_to"].is_null(), "{partial}");

        let full = now() - Duration::days(5);
        run(&env, id, "ok", full, json!({})).await?;
        run(&env, id, "partial", now() - Duration::days(2), json!({})).await?;
        run(&env, id, "error", now() - Duration::days(1), json!({})).await?;
        let r = row(&mut a, id).await?["recovery"].clone();
        let feed = &r["feeds"][0];
        assert_eq!(at(&feed["covered_to"]), Some(full), "{r}");
        assert!(feed["covered_from"].is_null(), "{r}");
        assert_eq!(feed["earlier"], "whole_record", "{r}");
        assert_eq!(feed["scope_limited"], false, "{r}");
        // these searches take no interval, so nothing is said about the next sync
        assert!(feed["preview"].is_null(), "{r}");

        // a sync the sign-in kept from some kinds of record says so
        run(&env, id, "ok", now(), json!({"not_granted": 2})).await?;
        let r = row(&mut a, id).await?["recovery"].clone();
        assert_eq!(r["feeds"][0]["scope_limited"], true, "{r}");
    }
    Ok(())
}

/// The account, the sync and the period are separate: an account that needs a new sign-in keeps the
/// period it read, and a queued sync shows until its job ends.
#[tokio::test]
async fn the_account_and_a_waiting_sync_are_said_apart_from_the_period() -> R {
    let env = Env::new(true).await?;
    let mut a = env.as_user(env.user("alex")).await?;
    let id = connection(&env, "smart", None).await?;
    let full = now() - Duration::days(5);
    run(&env, id, "ok", full, json!({})).await?;
    sqlx::query("update source set reconsent_needed_at = now() where id = $1")
        .bind(id)
        .execute(env.pool())
        .await?;
    let r = row(&mut a, id).await?["recovery"].clone();
    assert_eq!(r["feeds"][0]["connected"], false, "{r}");
    assert_eq!(at(&r["feeds"][0]["covered_to"]), Some(full), "{r}");

    // the person signs in again: connected, its first sync waits, and nothing newer is covered yet
    sqlx::query("update source set reconsent_needed_at = null where id = $1")
        .bind(id)
        .execute(env.pool())
        .await?;
    let mut c = env.pool().acquire().await?;
    ownhealth_core::sources::enqueue_poll(&mut c, id).await?;
    drop(c);
    let r = row(&mut a, id).await?["recovery"].clone();
    assert_eq!(r["running"], true, "{r}");
    assert_eq!(r["feeds"][0]["connected"], true, "{r}");
    assert_eq!(at(&r["feeds"][0]["covered_to"]), Some(full), "{r}");

    // a run row a stopped worker left open is not a sync that runs
    sqlx::query("update job set state = 'done', finished_at = now() where kind = 'source.poll'")
        .execute(env.pool())
        .await?;
    sqlx::query("insert into source_run (source_id, trigger) values ($1, 'poll')")
        .bind(id)
        .execute(env.pool())
        .await?;
    let r = row(&mut a, id).await?["recovery"].clone();
    assert_eq!(r["running"], false, "{r}");
    Ok(())
}

/// A new sign-in may open another account, so what an earlier one read is not known to be read with it. The
/// answer is the one of a connection that never synced, until a sync of the new sign-in ends ok.
#[tokio::test]
async fn a_new_sign_in_starts_with_no_period_known() -> R {
    let env = Env::new(true).await?;
    let mut a = env.as_user(env.user("alex")).await?;
    let id = connection(&env, "smart", None).await?;
    let never = row(&mut a, id).await?["recovery"].clone();
    let sign_in = "update source set oauth_grant_id = gen_random_uuid() where id = $1";
    // a run belongs to the sign-in it began with
    let synced = "update source_run r set oauth_grant_id = s.oauth_grant_id from source s \
                  where s.id = r.source_id and s.id = $1 and r.oauth_grant_id is null";
    for days in [5, 1] {
        sqlx::query(sign_in).bind(id).execute(env.pool()).await?;
        assert_eq!(row(&mut a, id).await?["recovery"], never, "{days}");
        let full = now() - Duration::days(days);
        run(&env, id, "ok", full, json!({"not_granted": 2})).await?;
        sqlx::query(synced).bind(id).execute(env.pool()).await?;
        let r = row(&mut a, id).await?["recovery"].clone();
        assert_eq!(at(&r["feeds"][0]["covered_to"]), Some(full), "{r}");
        assert_eq!(r["feeds"][0]["earlier"], "whole_record", "{r}");
    }
    Ok(())
}

/// Open Wearables: each vendor on its own, from the cursor its polls left.
#[tokio::test]
async fn each_open_wearables_vendor_says_what_it_read_and_what_the_next_sync_reads() -> R {
    let env = Env::new(true).await?;
    let mut a = env.as_user(env.user("alex")).await?;
    let t = now() - Duration::minutes(10);
    let day = |d: i64| t - Duration::days(d);
    let cursor = json!({
        "providers": {"polar": t, "oura": day(12), "whoop": t},
        "covered": {
            "polar": {"from": day(30), "to": t, "first_pull": true},
            "oura": {"from": day(20), "to": day(12)},
        },
        "connections": {
            "polar": {"status": "active", "last_synced_at": t, "observed_at": t},
            "oura": {"status": "revoked", "last_synced_at": day(12), "observed_at": t},
            "whoop": {"status": "active", "last_synced_at": null, "observed_at": t},
        },
    });
    let id = connection(&env, "openwearables", Some(cursor)).await?;
    let r = row(&mut a, id).await?["recovery"].clone();
    let feed = |p: &str| {
        r["feeds"]
            .as_array()
            .and_then(|f| f.iter().find(|f| f["provider"] == p).cloned())
            .unwrap_or(Value::Null)
    };
    let polar = feed("polar");
    assert_eq!(
        (polar["connected"].clone(), polar["catching_up"].clone()),
        (json!(true), json!(false)),
        "{r}"
    );
    assert_eq!(
        (at(&polar["covered_from"]), at(&polar["covered_to"])),
        (Some(day(30)), Some(t)),
        "{r}"
    );
    assert_eq!(polar["earlier"], "not_requested", "{r}");
    assert!(polar["preview"].is_null(), "{r}");

    // ended at the vendor: what a sync would read once the account is back, with its limit
    let oura = feed("oura");
    assert_eq!(oura["connected"], false, "{r}");
    assert_eq!(oura["earlier"], "unknown", "{r}");
    assert_eq!(at(&oura["preview"]["from"]), Some(day(19)), "{r}");
    assert!(at(&oura["preview"]["to"]).is_some_and(|to| to >= t), "{r}");
    assert!(oura["preview"]["days_per_sync"].as_i64().is_some_and(|n| n > 0), "{r}");

    // connected and polled, but the vendor never said it synced: not known, not empty and not complete
    let whoop = feed("whoop");
    assert_eq!(whoop["connected"], true, "{r}");
    assert!(whoop["covered_to"].is_null(), "{r}");
    assert_eq!(whoop["earlier"], "unknown", "{r}");
    Ok(())
}

/// Only a person who manages the connection is sent it, and an inbox or the provider directory has none.
#[tokio::test]
async fn only_a_manager_is_sent_the_period_and_only_for_a_connection() -> R {
    let env = Env::new(true).await?;
    let mut a = env.as_user(env.user("alex")).await?;
    let id = connection(&env, "smart", None).await?;
    let (nightscout, brands) = (
        connection(&env, "nightscout", None).await?,
        connection(&env, "brands", None).await?,
    );
    assert!(row(&mut a, id).await?["recovery"].is_object(), "positive control");
    let one = a.get(&format!("/api/inboxes/{id}/health")).await?;
    assert!(one.json["recovery"].is_object(), "{}", one.json);
    for other in [nightscout, brands] {
        let r = row(&mut a, other).await?;
        assert!(r["id"].is_string() && r.get("recovery").is_none(), "{r}");
    }
    // Sam reads Alex's records but does not manage them
    sqlx::query(
        "update profile_grant set categories = array_append(categories, 'read:records') \
         where user_id = $1 and profile_id = $2",
    )
    .bind(env.user("sam"))
    .bind(env.profile("alex"))
    .execute(env.pool())
    .await?;
    let mut s = env.as_user(env.user("sam")).await?;
    let seen = row(&mut s, id).await?;
    assert_eq!(seen["can_manage"], false, "{seen}");
    assert!(seen.get("recovery").is_none(), "a viewer is sent the period: {seen}");
    Ok(())
}
