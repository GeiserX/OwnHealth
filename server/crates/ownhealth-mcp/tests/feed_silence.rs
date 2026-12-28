//! get_wearables says since when a push feed brought no new readings, only to a token that may read the
//! wearables. Synthetic data for Alex Rivera.

mod common;

use chrono::{DateTime, Duration, Utc};
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

/// Alex's phone with an interval of 36 hours, added 30 days ago, whose last new readings came
/// `hours` ago; an empty push came since.
async fn feed(w: &World, hours: i64) -> anyhow::Result<(Uuid, DateTime<Utc>)> {
    let id: Uuid = sqlx::query_scalar(
        "insert into source (household_id, profile_id, kind, label, config, created_at) \
         select household_id, id, 'health_auto_export', 'iPhone de Alex', '{\"expected_hours\": 36}', \
         now() - interval '30 days' from profile where id = $1 returning id",
    )
    .bind(w.pid("alex"))
    .fetch_one(&w.db.pool)
    .await?;
    let last = Utc::now() - Duration::hours(hours);
    for (at, new) in [(last, 40), (Utc::now(), 0)] {
        sqlx::query(
            "insert into source_run (source_id, trigger, started_at, finished_at, status, items_new) \
             values ($1, 'push', $2, $2, 'ok', $3)",
        )
        .bind(id)
        .bind(at)
        .bind(new)
        .execute(&w.db.pool)
        .await?;
    }
    Ok((id, last))
}

/// The limitations of the 14 days up to `days_ago` that speak of missing readings.
async fn said(c: &Client, days_ago: i64) -> anyhow::Result<Vec<String>> {
    let to = today() - Duration::days(days_ago);
    let env = c
        .call(
            "get_wearables",
            json!({"profile": "alex", "from": to - Duration::days(13), "to": to}),
        )
        .await?
        .ok();
    Ok(env["limitations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|text| text.contains("No new readings"))
        .map(String::from)
        .collect())
}

#[tokio::test]
async fn get_wearables_says_since_when_no_readings_arrived() -> R {
    let w = world().await?;
    let (id, last) = feed(&w, 72).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let text = said(&c, 0).await?;
    assert_eq!(text.len(), 1, "{text:?}");
    assert!(
        text[0].contains(&format!(
            "from Health Auto Export since {}",
            last.format("%Y-%m-%dT%H:%MZ")
        )),
        "{text:?}"
    );
    assert!(text[0].contains("it is not zero"), "{text:?}");
    // the days before the silence began
    assert!(said(&c, 10).await?.is_empty());
    // inside its own interval, without one, then switched off
    for change in [
        "config = '{\"expected_hours\": 168}'",
        "config = '{}'",
        "config = '{\"expected_hours\": 36}', enabled = false",
    ] {
        w.exec(&format!("update source set {change} where id = '{id}'")).await?;
        assert!(said(&c, 0).await?.is_empty(), "{change}");
    }
    Ok(())
}

/// A token without `read:wearables` learns nothing of the feed: the tool refuses it, and the status
/// neither names the feed nor counts its notice.
#[tokio::test]
async fn a_token_without_the_wearables_learns_nothing_of_the_feed() -> R {
    let w = world().await?;
    let narrow = w.tok_scopes(without(&["read:wearables"])).await?;
    let mut before = Vec::new();
    for token in [&w.tok().await?, &narrow] {
        let c = w.connect_real(token).await?;
        let env = c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
        before.push(env["data"]["review_open"].as_i64().unwrap_or_default());
    }
    let (id, _) = feed(&w, 72).await?;
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, ref_table, ref_id, payload) \
         select household_id, id, 'source_gap', 'source', $2, $3 from profile where id = $1",
    )
    .bind(w.pid("alex"))
    .bind(id)
    .bind(json!({"feed": "health_auto_export", "message": {"en": "No new readings have arrived from Health Auto Export."}}))
    .execute(&w.db.pool)
    .await?;

    let c = w.connect_real(&w.tok().await?).await?;
    let env = c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
    assert_eq!(
        env["data"]["review_open"],
        json!(before[0] + 1),
        "a full token counts it"
    );

    let c = w.connect_real(&narrow).await?;
    let env = c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
    assert_eq!(env["data"]["review_open"].as_i64().unwrap_or_default(), before[1]);
    assert!(!dumps(&env).contains("Health Auto Export"), "{env}");
    let refused = c
        .call_tool(
            "get_wearables",
            json!({"profile": "alex", "from": today() - Duration::days(7), "to": today()}),
        )
        .await?
        .err();
    assert_eq!(refused["code"], "scope_missing", "{refused}");
    assert!(!dumps(&refused).contains("Health Auto Export"), "{refused}");
    Ok(())
}
