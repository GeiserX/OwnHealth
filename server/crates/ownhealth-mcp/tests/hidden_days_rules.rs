//! Issue 616: what the rule pack and the risk calculators tell an agent rests on no wearable day that is hidden
//! from it. Each answer is the one of a profile that never had those days, hash included. The person's pages
//! keep every day.

mod common;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use common::*;
use ownhealth_core::audit::{AuditEvent, write_audit};
use serde_json::{Value, json};
use uuid::Uuid;

/// The day the tests count back from, read once: a run that passes midnight keeps its dates.
fn day(ago: i64) -> NaiveDate {
    static REFERENCE: std::sync::OnceLock<NaiveDate> = std::sync::OnceLock::new();
    *REFERENCE.get_or_init(|| Utc::now().date_naive()) - Duration::days(ago)
}

fn noon(ago: i64) -> anyhow::Result<DateTime<Utc>> {
    day(ago)
        .and_hms_opt(12, 0, 0)
        .map(|t| t.and_utc())
        .ok_or_else(|| anyhow::anyhow!("bad time"))
}

/// An import with one sample a day of every metric the rules and the calculators read.
async fn import(w: &World, src: &str, device: &str, age_min: i32, ago: &[i64], values: &[(&str, f32)]) -> R {
    let pid = w.pid("alex");
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes) \
         values ($1, $2, decode(md5($3), 'hex'), 'application/zip', 1) returning id",
    )
    .bind(w.family.household_id)
    .bind(pid)
    .bind(src)
    .fetch_one(&w.db.pool)
    .await?;
    sqlx::query(
        "insert into src (id, profile_id, kind, document_id, import_ref, label, actor_kind, created_at) \
         values ($1, $2, 'apple_health', $3, 'export.xml', 'Apple Health export', 'system', \
         now() - make_interval(mins => $4))",
    )
    .bind(src)
    .bind(pid)
    .bind(doc)
    .bind(age_min)
    .execute(&w.db.pool)
    .await?;
    let sid: i16 = sqlx::query_scalar(
        "with s as (insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', $2) \
         on conflict do nothing returning id) select id from s union all \
         select id from wearable_source where profile_id = $1 and provider = 'apple_health' and device = $2 limit 1",
    )
    .bind(pid)
    .bind(device)
    .fetch_one(&w.db.pool)
    .await?;
    for d in ago {
        for (metric, v) in values {
            sqlx::query(
                "insert into wearable_sample (profile_id, metric, t, t_end, v, tz_offset_min, source_id, document_id) \
                 values ($1, $2, $3, $4, $5, 0, $6, $7)",
            )
            .bind(pid)
            .bind(metric)
            .bind(noon(*d)?)
            .bind((*metric == "sleep_asleep").then_some(noon(*d)? + Duration::hours(1)))
            .bind(v)
            .bind(sid)
            .bind(doc)
            .execute(&w.db.pool)
            .await?;
        }
    }
    let mut c = w.conn().await?;
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut c, pid, None, None).await?;
    Ok(())
}

/// The lab values and the smoking status SCORE2 and PREVENT need, with no office blood pressure.
async fn risk_inputs(w: &World) -> R {
    w.exec("update profile set country = 'ES'").await?;
    let pid = w.pid("alex");
    let mut c = w.conn().await?;
    let on = day(60).to_string();
    for (name, group, value) in [
        ("Total cholesterol", "total_cholesterol", "212"),
        ("HDL-C", "hdl_c", "52"),
    ] {
        let o = obs(name, value, Some("mg/dL"), group, None, &on).printed("report_key", json!("synthetic-lipids"));
        add_obs(&mut c, pid, o, None).await?;
    }
    let o = obs("Smoking status", "Never smoked", None, "smoking_status", None, &on)
        .category("survey")
        .text("Never smoked")
        .printed("value_code", json!("266919005"));
    add_obs(&mut c, pid, o, None).await?;
    Ok(())
}

const OLD: [(&str, f32); 6] = [
    ("hr_resting", 55.0),
    ("steps", 8000.0),
    ("vo2max", 40.0),
    ("sleep_asleep", 420.0),
    ("hrv_rmssd", 45.0),
    ("bp_systolic", 118.0),
];
const NEW: [(&str, f32); 6] = [
    ("hr_resting", 75.0),
    ("steps", 2000.0),
    ("vo2max", 30.0),
    ("sleep_asleep", 300.0),
    ("hrv_rmssd", 20.0),
    ("bp_systolic", 158.0),
];

const WATCH: &str = "Apple Watch";
const HIDDEN: &str = "src_rules_hidden";

/// Everything the rules and the calculators tell an agent about Alex, as the text it gets. Only the time of the
/// answer is taken out. Each round has its own token: one token may not make many calls in a row.
async fn answers(w: &World) -> anyhow::Result<Vec<(String, String)>> {
    let c = w.connect_real(&w.tok().await?).await?;
    let mut out = Vec::new();
    for (tool, args) in [
        ("get_health_status", json!({"profile": "alex"})),
        (
            "get_health_status",
            json!({"profile": "alex", "as_of": day(2).to_string()}),
        ),
        ("check_drug", json!({"profile": "alex", "drug": "simvastatin"})),
    ] {
        let mut env = c.call(tool, args.clone()).await?.ok();
        env["generated_at"] = Value::Null;
        out.push((format!("{tool} {args}"), env.to_string()));
    }
    for uri in [
        "ownhealth://profile/alex/status",
        "ownhealth://profile/alex/calculators",
        "ownhealth://profiles",
    ] {
        let mut read: Value = serde_json::from_str(&c.read_text(uri).await?)?;
        if read.get("generated_at").is_some() {
            read["generated_at"] = Value::Null;
        }
        out.push((uri.into(), read.to_string()));
    }
    let md = "ownhealth://profile/alex/status.md";
    out.push((md.into(), c.read_text(md).await?));
    Ok(out)
}

/// The `state_hash` and the `calculators_hash` an agent gets.
async fn agent_hashes(w: &World) -> anyhow::Result<(Value, Value)> {
    let c = w.connect_real(&w.tok().await?).await?;
    let status = c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
    let calculators: Value = serde_json::from_str(&c.read_text("ownhealth://profile/alex/calculators").await?)?;
    Ok((
        status["data"]["state_hash"].clone(),
        calculators["calculators_hash"].clone(),
    ))
}

/// The same two hashes on the person's pages.
async fn page_hashes(w: &World) -> anyhow::Result<(Value, Value)> {
    let (mut c, pid) = (w.conn().await?, w.pid("alex"));
    let page = ownhealth_rules::dashboard(&mut c, pid, day(0), "en", &all()).await?;
    let calculators = ownhealth_rules::calc::document(&mut c, pid, day(0)).await?;
    Ok((page["state_hash"].clone(), calculators["calculators_hash"].clone()))
}

async fn hide(w: &World, src: &str) -> R {
    let done = sqlx::query("update src set document_detached = true where id = $1")
        .bind(src)
        .execute(&w.db.pool)
        .await?;
    assert_eq!(done.rows_affected(), 1);
    Ok(())
}

/// Ask before the profile has the days of a second import and after, with that import hidden. Every answer
/// that changed is named.
async fn assert_no_trace(w: &World, device: &str, ago: &[i64]) -> R {
    let before = answers(w).await?;
    let page = page_hashes(w).await?;
    import(w, HIDDEN, device, 1, ago, &NEW).await?;
    hide(w, HIDDEN).await?;
    assert_ne!(page, page_hashes(w).await?, "the person's pages read the days");
    let after = answers(w).await?;
    let changed: Vec<_> = before.iter().zip(&after).filter(|(b, a)| b != a).collect();
    assert!(changed.is_empty(), "{changed:#?}");
    Ok(())
}

#[tokio::test]
async fn newer_hidden_days_leave_no_trace_in_what_the_rules_tell_an_agent() -> R {
    let w = world().await?;
    risk_inputs(&w).await?;
    import(&w, "src_rules_older", WATCH, 60, &[10, 11, 12], &OLD).await?;
    assert_no_trace(&w, WATCH, &[1, 2, 3]).await
}

#[tokio::test]
async fn hidden_days_alone_leave_no_trace_in_what_the_rules_tell_an_agent() -> R {
    let w = world().await?;
    risk_inputs(&w).await?;
    assert_no_trace(&w, WATCH, &[1, 2, 3]).await
}

/// The hidden days come from a second device and are more and newer, so that device would win the choice.
#[tokio::test]
async fn hidden_days_do_not_choose_the_device_of_a_rule() -> R {
    let w = world().await?;
    risk_inputs(&w).await?;
    import(&w, "src_rules_older", WATCH, 60, &[10, 11, 12], &OLD).await?;
    assert_no_trace(&w, "Apple Watch Ultra", &[1, 2, 3, 4, 5]).await
}

/// An office reading decides the blood pressure, with or without wearable days, hidden or not.
#[tokio::test]
async fn an_office_reading_keeps_every_calculator_as_it_was() -> R {
    let w = world().await?;
    risk_inputs(&w).await?;
    let on = day(30).to_string();
    let office = obs("Systolic", "124", Some("mm[Hg]"), "bp_systolic", None, &on).category("vital-signs");
    add_obs(&mut *w.conn().await?, w.pid("alex"), office, None).await?;
    let before = agent_hashes(&w).await?.1;
    import(&w, HIDDEN, WATCH, 1, &[1, 2, 3], &NEW).await?;
    assert_eq!(agent_hashes(&w).await?.1, before, "visible days");
    hide(&w, HIDDEN).await?;
    assert_eq!(agent_hashes(&w).await?.1, before, "hidden days");
    assert_eq!(page_hashes(&w).await?.1, before, "the page");
    Ok(())
}

/// With no hidden day an agent and the page have the same hashes, and the agent's read stores the state as before.
/// With a hidden day the agent's state is not stored, and no answer gives the agent the page's hash: the access
/// log, which has the hash of each page view, does not show it.
#[tokio::test]
async fn an_agent_shares_the_hash_of_the_page_only_while_it_sees_every_day() -> R {
    let w = world().await?;
    risk_inputs(&w).await?;
    let stored = async || -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "select 'sha256:' || encode(state_hash, 'hex') from state_snapshot where profile_id = $1",
        )
        .bind(w.pid("alex"))
        .fetch_all(&w.db.pool)
        .await?)
    };
    import(&w, "src_rules_older", WATCH, 60, &[10, 11, 12], &OLD).await?;
    import(&w, HIDDEN, WATCH, 1, &[1, 2, 3], &NEW).await?;
    let agent = agent_hashes(&w).await?;
    assert_eq!(stored().await?, vec![agent.0.as_str().unwrap_or_default()]);
    assert_eq!(agent, page_hashes(&w).await?);

    hide(&w, HIDDEN).await?;
    let page = page_hashes(&w).await?;
    assert_eq!(page, agent, "the page keeps every day");
    let mut view = AuditEvent::new("user", "ui", "read");
    view.profile_id = Some(w.pid("alex"));
    view.tool = Some("GET /api/profiles/{p}/dashboard".into());
    view.resource_type = Some("state".into());
    view.resource_ids = Some(vec![page.0.as_str().unwrap_or_default().into()]);
    let mut tx = w.db.pool.begin().await?;
    write_audit(&mut tx, &view).await?;
    tx.commit().await?;

    let hidden = agent_hashes(&w).await?;
    assert_ne!(hidden.0, page.0);
    assert_ne!(hidden.1, page.1);
    assert_eq!(
        stored().await?,
        vec![page.0.as_str().unwrap_or_default()],
        "the stored state is the page's"
    );
    let c = w.connect_real(&w.tok().await?).await?;
    let log = c.read_text("ownhealth://profile/alex/access-log").await?;
    assert!(log.contains("GET /api/profiles/{p}/dashboard"), "{log}");
    for hash in [&page.0, &page.1] {
        let hash = hash
            .as_str()
            .and_then(|h| h.strip_prefix("sha256:"))
            .unwrap_or_default();
        assert!(!hash.is_empty() && !log.contains(hash), "{log}");
    }
    Ok(())
}
