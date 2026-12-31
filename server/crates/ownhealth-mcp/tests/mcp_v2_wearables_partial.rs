//! get_wearables on a day whose source has data in clearly fewer hours than another source of that day:
//! the answer names both and their hours, and only when the caller may see the other source's day.

mod common;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use common::*;
use ownhealth_ingest_structured::wearables;
use serde_json::{Value, json};
use uuid::Uuid;

const WATCH_EXPORT: &str = "src_partial_watch";
const PHONE_EXPORT: &str = "src_partial_phone";

fn day() -> NaiveDate {
    today() - Duration::days(3)
}

fn at(hour: i64) -> DateTime<Utc> {
    wearables::day_start(day()) + Duration::hours(hour)
}

/// One synthetic Apple Health export of Alex's: a document and its citation.
async fn export(w: &World, src: &str) -> anyhow::Result<Uuid> {
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes) \
         values ($1, $2, decode(md5($3), 'hex'), 'application/zip', 1) returning id",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(src)
    .fetch_one(&w.db.pool)
    .await?;
    sqlx::query(
        "insert into src (id, profile_id, kind, document_id, import_ref, label, actor_kind) \
         values ($1, $2, 'apple_health', $3, 'export.xml', 'Apple Health export', 'system')",
    )
    .bind(src)
    .bind(w.pid("alex"))
    .bind(doc)
    .execute(&w.db.pool)
    .await?;
    Ok(doc)
}

/// A source of Alex's that reads the heart rate every 5 minutes for `hours` hours of the day, from 07:00.
async fn pulse(w: &World, provider: &str, device: &str, hours: i64, v: f32, doc: Option<Uuid>) -> anyhow::Result<i16> {
    let p = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, $2, $3) returning id",
    )
    .bind(p)
    .bind(provider)
    .bind(device)
    .fetch_one(&w.db.pool)
    .await?;
    sqlx::query(
        "insert into wearable_sample (profile_id, metric, t, v, tz_offset_min, source_id, document_id) \
         select $1, 'hr', $2::timestamptz + n * interval '5 minutes', $3, 0, $4, $5 \
         from generate_series(0, $6::int8 * 12 - 1) n",
    )
    .bind(p)
    .bind(at(7))
    .bind(v)
    .bind(sid)
    .bind(doc)
    .bind(hours)
    .execute(&w.db.pool)
    .await?;
    let mut conn = w.conn().await?;
    wearables::recompute_rollups(&mut conn, p, None, None).await?;
    Ok(sid)
}

/// The watch of the morning (5 hours, 70 a minute) and the phone of the whole day (14 hours, 80).
async fn watch_and_phone(w: &World) -> anyhow::Result<(i16, i16)> {
    let doc = export(w, WATCH_EXPORT).await?;
    let watch = pulse(w, "apple_health", "Apple Watch", 5, 70.0, Some(doc)).await?;
    let doc = export(w, PHONE_EXPORT).await?;
    let phone = pulse(w, "apple_health", "iPhone", 14, 80.0, Some(doc)).await?;
    Ok((watch, phone))
}

/// The answers of the summary and of the series, each with exactly one item: the day's heart rate.
async fn answers(w: &World) -> anyhow::Result<Vec<Value>> {
    let c = w.connect_real(&w.tok().await?).await?;
    let mut out = Vec::new();
    for view in ["summary", "series"] {
        let env = c
            .call(
                "get_wearables",
                json!({"profile": "alex", "view": view, "metric": "hr",
                       "from": (today() - Duration::days(9)).to_string(), "to": today().to_string()}),
            )
            .await?
            .ok();
        assert_eq!(env["data"]["items"].as_array().map(Vec::len), Some(1), "{env}");
        assert_eq!(env["data"]["items"][0]["date"], day().to_string(), "{env}");
        out.push(env);
    }
    Ok(out)
}

/// Whether a limitation explains what a partial day is.
fn explains(env: &Value) -> bool {
    env["limitations"]
        .as_array()
        .is_some_and(|l| l.iter().any(|x| x.as_str().is_some_and(|s| s.contains("partial_day"))))
}

fn device(name: &str) -> Value {
    json!({"trust": "untrusted_text", "origin": "fhir_note", "text": name})
}

#[tokio::test]
async fn a_partial_day_names_both_sources_and_a_preference_changes_the_day_and_its_citation() -> R {
    let w = world().await?;
    let (watch, phone) = watch_and_phone(&w).await?;
    for env in answers(&w).await? {
        let item = &env["data"]["items"][0];
        assert_eq!(
            (&item["value"], &item["src"]),
            (&json!(70.0), &json!(WATCH_EXPORT)),
            "{env}"
        );
        assert_eq!(
            item["partial_day"],
            json!({"source": device("Apple Watch"), "hours_with_data": 5,
                   "other_source": device("iPhone"), "other_hours_with_data": 14,
                   "gaps": [{"from": "12:00", "to": "21:00"}]}),
            "{env}"
        );
        assert!(explains(&env), "{env}");
    }
    let mut conn = w.conn().await?;
    wearables::set_priority(&mut conn, w.pid("alex"), "hr", &[phone, watch]).await?;
    drop(conn);
    for env in answers(&w).await? {
        let item = &env["data"]["items"][0];
        assert_eq!(
            (&item["value"], &item["src"]),
            (&json!(80.0), &json!(PHONE_EXPORT)),
            "{env}"
        );
        assert!(item.get("partial_day").is_none() && !explains(&env), "{env}");
    }
    Ok(())
}

/// Minimal mode names no device. The answer still fits the schema the tool lists.
#[tokio::test]
async fn a_partial_day_in_minimal_mode_keeps_the_hours_and_names_no_device() -> R {
    let w = world().await?;
    watch_and_phone(&w).await?;
    let token = w
        .token(Tok {
            identity_mode: "minimal",
            ..Tok::default()
        })
        .await?;
    let c = w.connect_real(&token).await?;
    let from = (today() - Duration::days(9)).to_string();
    let args =
        json!({"profile": w.handle(&token, "alex").await?, "metric": "hr", "from": from, "to": today().to_string()});
    let env = c.call("get_wearables", args).await?.ok();
    let partial = &env["data"]["items"][0]["partial_day"];
    assert_eq!(
        *partial,
        json!({"source": null, "hours_with_data": 5, "other_source": null, "other_hours_with_data": 14,
               "gaps": [{"from": "12:00", "to": "21:00"}]}),
        "{env}"
    );
    let listed = ownhealth_mcp::tools::wearables::SPEC.as_mcp();
    let schema =
        &listed["outputSchema"]["properties"]["data"]["properties"]["items"]["items"]["properties"]["partial_day"];
    assert!(schema.is_object(), "{listed}");
    let errors: Vec<String> = jsonschema::validator_for(schema)?
        .iter_errors(partial)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    Ok(())
}

/// The other source counts only when the caller may see its day.
#[tokio::test]
async fn a_source_the_caller_may_not_see_makes_no_day_partial() -> R {
    let w = world().await?;
    watch_and_phone(&w).await?;
    w.exec("update src set document_detached = true where id = 'src_partial_phone'")
        .await?;
    for env in answers(&w).await? {
        assert_eq!(env["data"]["items"][0]["src"], WATCH_EXPORT, "{env}");
        assert!(env["data"]["items"][0].get("partial_day").is_none(), "{env}");
        assert!(!explains(&env) && !dumps(&env).contains("iPhone"), "{env}");
    }
    Ok(())
}

/// The day of a source the caller may not see gives way to the other source's day, and nothing names it.
#[tokio::test]
async fn a_hidden_day_gives_way_to_the_other_source_and_is_not_named() -> R {
    let w = world().await?;
    watch_and_phone(&w).await?;
    w.exec("update src set document_detached = true where id = 'src_partial_watch'")
        .await?;
    for env in answers(&w).await? {
        let item = &env["data"]["items"][0];
        assert_eq!(
            (&item["value"], &item["src"]),
            (&json!(80.0), &json!(PHONE_EXPORT)),
            "{env}"
        );
        assert!(item.get("partial_day").is_none(), "{env}");
        assert!(!explains(&env) && !dumps(&env).contains("Apple Watch"), "{env}");
    }
    Ok(())
}

/// Neither does a vendor whose terms keep its data from agents.
#[tokio::test]
async fn a_withheld_vendor_makes_no_day_partial() -> R {
    let w = world().await?;
    let doc = export(&w, WATCH_EXPORT).await?;
    pulse(&w, "apple_health", "Apple Watch", 5, 70.0, Some(doc)).await?;
    pulse(&w, "oura", "Oura Ring", 14, 80.0, None).await?;
    for env in answers(&w).await? {
        assert!(env["data"]["items"][0].get("partial_day").is_none(), "{env}");
        assert!(!explains(&env) && !dumps(&env).contains("Oura"), "{env}");
    }
    Ok(())
}
