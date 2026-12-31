//! Apple Health days cite the exports that supplied their samples (issue #222). An import skips
//! samples it already has, so unchanged samples keep their first export. A day without an import
//! citation falls back to the newest export.

mod common;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use common::*;
use ownhealth_core::observations::{CommitOptions, commit_observation};
use ownhealth_core::provenance::SrcRef;
use serde_json::{Value, json};
use uuid::Uuid;

/// The day the tests count back from, read once: a run that passes midnight keeps its dates.
fn day(ago: i64) -> NaiveDate {
    static REFERENCE: std::sync::OnceLock<NaiveDate> = std::sync::OnceLock::new();
    *REFERENCE.get_or_init(today) - Duration::days(ago)
}

fn at(d: NaiveDate, h: u32) -> anyhow::Result<DateTime<Utc>> {
    d.and_hms_opt(h, 0, 0)
        .map(|t| t.and_utc())
        .ok_or_else(|| anyhow::anyhow!("bad time"))
}

/// One synthetic export: a document and its `apple_health` citation, made `age_min` minutes ago.
async fn export(w: &World, src: &str, age_min: i32) -> anyhow::Result<Uuid> {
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
        "insert into src (id, profile_id, kind, document_id, import_ref, label, actor_kind, created_at) \
         values ($1, $2, 'apple_health', $3, 'export.xml', 'Apple Health export', 'system', \
         now() - make_interval(mins => $4))",
    )
    .bind(src)
    .bind(w.pid("alex"))
    .bind(doc)
    .bind(age_min)
    .execute(&w.db.pool)
    .await?;
    Ok(doc)
}

/// A sample as an import commits it: the first export to bring it owns it.
async fn sample(
    w: &World,
    sid: i16,
    metric: &str,
    t: DateTime<Utc>,
    t_end: Option<DateTime<Utc>>,
    v: f32,
    doc: Option<Uuid>,
) -> R {
    sqlx::query(
        "insert into wearable_sample (profile_id, metric, t, t_end, v, tz_offset_min, source_id, document_id) \
         values ($1, $2, $3, $4, $5, 0, $6, $7) on conflict do nothing",
    )
    .bind(w.pid("alex"))
    .bind(metric)
    .bind(t)
    .bind(t_end)
    .bind(v)
    .bind(sid)
    .bind(doc)
    .execute(&w.db.pool)
    .await?;
    Ok(())
}

/// Export A holds days 5 and 4 ago and a night that ends on day 5; export B, made later, holds days 4
/// and 3 ago (day 4's first sample again, which A keeps, and one more). A manual sample with no
/// document sits on day 2. Returns the source and the two exports' documents.
async fn seed(w: &World) -> anyhow::Result<(i16, Uuid, Uuid)> {
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', 'Apple Watch') \
         returning id",
    )
    .bind(pid)
    .fetch_one(&w.db.pool)
    .await?;
    let a = export(w, "src_cite_export_a", 60).await?;
    sample(w, sid, "steps", at(day(5), 12)?, None, 4000.0, Some(a)).await?;
    sample(w, sid, "steps", at(day(4), 12)?, None, 5000.0, Some(a)).await?;
    // a night from 23:00 the day before to 06:00 on day 5 counts on day 5, the waking day
    sample(
        w,
        sid,
        "sleep_asleep",
        at(day(6), 23)?,
        Some(at(day(5), 6)?),
        420.0,
        Some(a),
    )
    .await?;
    let b = export(w, "src_cite_export_b", 1).await?;
    sample(w, sid, "steps", at(day(4), 12)?, None, 5000.0, Some(b)).await?;
    sample(w, sid, "steps", at(day(4), 18)?, None, 1000.0, Some(b)).await?;
    sample(w, sid, "steps", at(day(3), 12)?, None, 6000.0, Some(b)).await?;
    sample(w, sid, "steps", at(day(2), 12)?, None, 7000.0, None).await?;
    let mut conn = w.conn().await?;
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut conn, pid, None, None).await?;
    Ok((sid, a, b))
}

/// (date, src) of each item of `list`.
fn cited(env: &Value, list: &str) -> Vec<(String, Value)> {
    env["data"][list]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|p| (p["date"].as_str().unwrap_or_default().to_string(), p["src"].clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn expected() -> Vec<(String, Value)> {
    vec![
        (day(2).to_string(), json!("src_cite_export_b")),
        (day(3).to_string(), json!("src_cite_export_b")),
        (day(4).to_string(), json!("src_cite_export_b")),
        (day(5).to_string(), json!("src_cite_export_a")),
    ]
}

fn assert_step_day_links(env: &Value, list: &str) {
    let shared_day = day(4).to_string();
    if let Some(points) = env["data"][list].as_array() {
        for point in points {
            if point["date"] == shared_day {
                assert_eq!(point["based_on"], json!(["src_cite_export_a"]), "{env}");
            } else {
                assert!(point.get("based_on").is_none(), "{env}");
            }
        }
    }
}

#[tokio::test]
async fn get_wearables_cites_the_export_that_brought_each_day() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let window = |metric: &str| {
        json!({"profile": "alex", "view": "series", "metric": metric,
               "from": day(10).to_string(), "to": day(0).to_string()})
    };
    let steps = c.call("get_wearables", window("steps")).await?.ok();
    assert_eq!(cited(&steps, "items"), expected(), "{steps}");
    assert_step_day_links(&steps, "items");
    assert_eq!(steps["data"]["items"][2]["value"], 6000.0, "{steps}");
    // a night counts on its waking day, and cites the export that brought it
    let sleep = c.call("get_wearables", window("sleep_asleep")).await?.ok();
    assert_eq!(
        cited(&sleep, "items"),
        vec![(day(5).to_string(), json!("src_cite_export_a"))],
        "{sleep}"
    );
    // the summary's newest day: the manual sample, which keeps the newest export's citation
    let summary = c
        .call(
            "get_wearables",
            json!({"profile": "alex", "metric": "steps", "from": day(10).to_string(), "to": day(0).to_string()}),
        )
        .await?
        .ok();
    assert_eq!(
        cited(&summary, "items"),
        vec![(day(2).to_string(), json!("src_cite_export_b"))],
        "{summary}"
    );
    // a window that ends on day 5: the summary's newest day is export A's
    let older = c
        .call(
            "get_wearables",
            json!({"profile": "alex", "metric": "steps", "from": day(10).to_string(), "to": day(5).to_string()}),
        )
        .await?
        .ok();
    assert_eq!(
        cited(&older, "items"),
        vec![(day(5).to_string(), json!("src_cite_export_a"))],
        "{older}"
    );
    Ok(())
}

#[tokio::test]
async fn search_observations_cites_the_export_that_brought_each_day() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let search = |q: &str| {
        json!({"profile": "alex", "query": q, "category": "wearable", "detail": "full",
               "from": day(10).to_string(), "to": day(0).to_string()})
    };
    let steps = c.call("search_observations", search("steps")).await?.ok();
    assert_eq!(cited(&steps, "results"), expected(), "{steps}");
    assert_step_day_links(&steps, "results");
    let sleep = c.call("search_observations", search("sleep_asleep")).await?.ok();
    assert_eq!(
        cited(&sleep, "results"),
        vec![(day(5).to_string(), json!("src_cite_export_a"))],
        "{sleep}"
    );
    Ok(())
}

#[tokio::test]
async fn get_trend_cites_the_exports_inside_each_bucket() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let trend =
        |resolution: &str| json!({"profile": "alex", "code": "steps", "window": "P30D", "resolution": resolution});
    // get_trend lists its points oldest first
    let days = c.call("get_trend", trend("day")).await?.ok();
    let mut want = expected();
    want.reverse();
    assert_eq!(cited(&days, "points"), want, "{days}");
    assert_step_day_links(&days, "points");
    // a week cites each export inside it once, oldest first, and a week of one export cites it alone
    let monday = |d: NaiveDate| d - Duration::days(i64::from(d.weekday().num_days_from_monday()));
    let mut weeks: Vec<(NaiveDate, Vec<&str>)> = Vec::new();
    for (ago, src) in [
        (5, "src_cite_export_a"),
        (4, "src_cite_export_a"),
        (4, "src_cite_export_b"),
        (3, "src_cite_export_b"),
        (2, "src_cite_export_b"),
    ] {
        let k = monday(day(ago));
        match weeks.last_mut() {
            Some((b, srcs)) if *b == k => {
                if !srcs.contains(&src) {
                    srcs.push(src);
                }
            }
            _ => weeks.push((k, vec![src])),
        }
    }
    let want: Vec<(String, Value)> = weeks
        .into_iter()
        .map(|(k, srcs)| (k.to_string(), if srcs.len() > 1 { json!(srcs) } else { json!(srcs[0]) }))
        .collect();
    let by_week = c.call("get_trend", trend("week")).await?.ok();
    assert_eq!(cited(&by_week, "points"), want, "{by_week}");
    Ok(())
}

/// Partition preparation holds samples past its cutoff aside in staging, and the rollups count them.
/// A day whose newest owning export's sample sits only in staging cites that export.
#[tokio::test]
async fn a_staged_sample_counts_toward_its_days_citation() -> R {
    let w = world().await?;
    let (sid, _, b) = seed(&w).await?;
    w.exec("create table wearable_sample_ahead (like wearable_sample including defaults)")
        .await?;
    sqlx::query(
        "insert into wearable_sample_ahead (profile_id, metric, t, v, tz_offset_min, source_id, document_id) \
         values ($1, 'steps', $2, 500, 0, $3, $4)",
    )
    .bind(w.pid("alex"))
    .bind(at(day(5), 18)?)
    .bind(sid)
    .bind(b)
    .execute(&w.db.pool)
    .await?;
    let mut conn = w.conn().await?;
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut conn, w.pid("alex"), None, None).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let steps = c
        .call(
            "get_wearables",
            json!({"profile": "alex", "view": "series", "metric": "steps",
                   "from": day(10).to_string(), "to": day(0).to_string()}),
        )
        .await?
        .ok();
    let mut want = expected();
    want[3].1 = json!("src_cite_export_b");
    assert_eq!(cited(&steps, "items"), want, "{steps}");
    // the day's total counts the staged sample, so the citation matches what the day shows
    let five = steps["data"]["items"]
        .as_array()
        .and_then(|a| a.iter().find(|p| p["date"] == json!(day(5).to_string())))
        .cloned()
        .unwrap_or_default();
    assert_eq!(five["value"].as_f64(), Some(4500.0), "{steps}");
    Ok(())
}

#[tokio::test]
async fn brief_search_only_reads_citations_near_the_latest_wearable_day() -> R {
    let w = world().await?;
    let (sid, a, _) = seed(&w).await?;
    sample(&w, sid, "steps", at(day(400), 12)?, None, 1000.0, Some(a)).await?;
    let mut conn = w.conn().await?;
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut conn, w.pid("alex"), None, None).await?;
    drop(conn);

    // An old staged row fails if its document is read. A brief search should never reach it.
    w.exec(
        "create view wearable_sample_ahead as \
         select profile_id, metric, t, t_end, v, tz_offset_min, source_id, \
         (metric || '-invalid')::uuid as document_id from wearable_sample \
         where t < now() - interval '300 days'",
    )
    .await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let brief = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "steps", "category": "wearable"}),
        )
        .await?
        .ok();
    assert_eq!(
        cited(&brief, "results"),
        vec![(day(2).to_string(), json!("src_cite_export_b"))],
        "{brief}"
    );
    let _ = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "steps", "category": "wearable", "detail": "full"}),
        )
        .await?
        .err();
    Ok(())
}

/// The source ids the newest audit row of `tool` holds.
async fn audited(w: &World, tool: &str) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar::<_, Option<Vec<String>>>(
        "select src_ids from audit_event where tool = $1 and result_kind = 'ok' order by ts desc, id desc limit 1",
    )
    .bind(tool)
    .fetch_one(&w.db.pool)
    .await?
    .unwrap_or_default())
}

/// A day two exports share cites the newer one in `src` and the earlier one in `based_on`. The audit log
/// and the card of a later proposal name both, whichever form the call names the profile in (issue 557).
#[tokio::test]
async fn both_exports_of_a_shared_day_are_audited_and_reach_a_later_proposal() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    let both = ["src_cite_export_a".to_string(), "src_cite_export_b".to_string()];
    let shared = day(4).to_string();
    for by_handle in [false, true] {
        // its own token, so a proposal's context holds only what this form of call read
        let token = w.tok().await?;
        let profile = if by_handle {
            w.handle(&token, "alex").await?
        } else {
            "alex".to_string()
        };
        let c = w.connect_real(&token).await?;
        for (tool, args) in [
            (
                "search_observations",
                json!({"profile": profile, "query": "steps", "category": "wearable", "detail": "full",
                       "from": shared, "to": shared}),
            ),
            (
                "get_wearables",
                json!({"profile": profile, "view": "series", "metric": "steps", "from": shared, "to": shared}),
            ),
        ] {
            let answer = c.call(tool, args).await?;
            assert!(!answer.is_error, "{}", answer.raw);
            assert!(
                dumps(&answer.sc).contains("\"based_on\""),
                "the day must cite both exports: {}",
                answer.sc
            );
            let mut srcs = audited(&w, tool).await?;
            srcs.sort();
            assert_eq!(srcs, both, "{tool}, by handle: {by_handle}");
        }
        let r = c
            .call(
                "propose",
                json!({"profile": profile, "kind": "note", "payload": {"text": "Revisar los pasos de ese día."}}),
            )
            .await?;
        assert!(!r.is_error, "{}", r.raw);
        let mut context: Vec<String> = sqlx::query_scalar::<_, Option<Vec<String>>>(
            "select context_src_ids from review_item where kind = 'agent_proposal' and proposed_by_token = $1",
        )
        .bind(w.token_id(&token).await?)
        .fetch_one(&w.db.pool)
        .await?
        .unwrap_or_default();
        context.sort();
        assert_eq!(context, both, "by handle: {by_handle}");
    }
    Ok(())
}

/// [date, src, based_on] of each step day `tool` returns, newest first (`based_on` is null when absent).
fn step_days(env: &Value, list: &str) -> Vec<Value> {
    env["data"][list]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| json!([p["date"], p["src"], p["based_on"]]))
        .collect()
}

/// Read the steps with both tools, naming the profile by its slug and by its handle. Each answer must hold
/// exactly `want`, and none may name `hidden` anywhere.
async fn assert_step_days(w: &World, want: &[Value], hidden: Option<&str>) -> R {
    let token = w.tok().await?;
    let handle = w.handle(&token, "alex").await?;
    let c = w.connect_real(&token).await?;
    let (from, to) = (day(10).to_string(), day(0).to_string());
    for profile in ["alex", handle.as_str()] {
        for (tool, list, args) in [
            (
                "get_wearables",
                "items",
                json!({"profile": profile, "view": "series", "metric": "steps", "from": from, "to": to}),
            ),
            (
                "search_observations",
                "results",
                json!({"profile": profile, "query": "steps", "category": "wearable", "detail": "full",
                       "from": from, "to": to}),
            ),
        ] {
            let answer = c.call(tool, args).await?;
            assert!(!answer.is_error, "{}", answer.raw);
            assert_eq!(
                step_days(&answer.sc, list),
                want,
                "{tool}, profile {profile}: {}",
                answer.sc
            );
            if let Some(hidden) = hidden {
                assert!(
                    !dumps(&answer.raw).contains(hidden),
                    "{tool}, profile {profile} names the hidden source: {}",
                    answer.raw
                );
            }
        }
    }
    Ok(())
}

/// Every step day of `seed`, while the caller may see both exports.
fn all_step_days() -> Vec<Value> {
    vec![
        json!([day(2).to_string(), "src_cite_export_b", null]),
        json!([day(3).to_string(), "src_cite_export_b", null]),
        json!([day(4).to_string(), "src_cite_export_b", ["src_cite_export_a"]]),
        json!([day(5).to_string(), "src_cite_export_a", null]),
    ]
}

/// The step days that rest on export B alone.
fn later_export_step_days() -> Vec<Value> {
    all_step_days().into_iter().take(2).collect()
}

/// A shared day whose earlier export is detached from its document is left out, whichever form names the
/// profile (issue 568). Deleting a document clears `src.document_id`, and the day then stops citing that
/// source, so the test sets the flag itself and keeps the link.
#[tokio::test]
async fn a_shared_day_is_left_out_when_its_earlier_export_is_detached() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    assert_step_days(&w, &all_step_days(), None).await?;
    let done = sqlx::query("update src set document_detached = true where id = 'src_cite_export_a'")
        .execute(&w.db.pool)
        .await?;
    assert_eq!(done.rows_affected(), 1);
    assert_step_days(&w, &later_export_step_days(), Some("src_cite_export_a")).await
}

/// The same when the earlier export's document is on another profile (issue 568). Moving a document also
/// deletes its samples, so the test moves the document row alone, as a read sees it when the move commits
/// between the read of the days and the check of their sources.
#[tokio::test]
async fn a_shared_day_is_left_out_when_its_earlier_export_is_on_another_profile() -> R {
    let w = world().await?;
    let (_, a, _) = seed(&w).await?;
    assert_step_days(&w, &all_step_days(), None).await?;
    let done = sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(w.pid("lucia"))
        .bind(a)
        .execute(&w.db.pool)
        .await?;
    assert_eq!(done.rows_affected(), 1);
    assert_step_days(&w, &later_export_step_days(), Some("src_cite_export_a")).await
}

/// `prune` reads `based_on` as source ids: a fact that rests on a hidden one goes, and an id that is no
/// hidden source (a document id, a null) changes nothing.
#[test]
fn prune_drops_a_fact_that_rests_on_a_hidden_source_and_no_other() {
    use ownhealth_mcp::gate::{Why, Withheld, prune};
    let hidden = std::collections::HashMap::from([("src_hidden".to_string(), Why::Sensitive)]);
    let kept = json!({"src": "src_a", "based_on": ["src_b", "doc_2026-10-20_3fa85f64", null]});
    let rests = json!({"src": "src_a", "based_on": ["src_b", "src_hidden"]});
    let quote = json!({"quote": "Made up.", "based_on": ["src_hidden"]});
    let mut withheld = Withheld::default();
    let out = prune(
        json!({"items": [kept, rests, quote], "one": rests, "other": kept}),
        &hidden,
        &mut withheld,
    );
    assert_eq!(out, json!({"items": [kept], "one": null, "other": kept}));
    assert_eq!(withheld.sensitive, 3);
}

/// A fact that rests on a foreign source is not counted, whatever else hides it and wherever it is cited.
#[test]
fn prune_does_not_count_a_fact_that_also_rests_on_a_foreign_source() {
    use ownhealth_mcp::gate::{Why, Withheld, prune};
    let hidden = std::collections::HashMap::from([
        ("src_sensitive".to_string(), Why::Sensitive),
        ("src_foreign".to_string(), Why::Foreign),
    ]);
    let facts = json!([
        {"src": "src_sensitive", "based_on": ["src_foreign"]},
        {"src": "src_foreign", "based_on": ["src_sensitive"]},
        {"src": "src_a", "based_on": ["src_sensitive", "src_foreign"]},
        {"src": "src_a", "based_on": ["src_sensitive"]},
    ]);
    let mut withheld = Withheld::default();
    assert_eq!(prune(facts, &hidden, &mut withheld), json!([]));
    assert_eq!(withheld.sensitive, 1);
}

/// Hide an export: its source loses its document, as in the tests above.
async fn detach(w: &World, src: &str) -> R {
    let done = sqlx::query("update src set document_detached = true where id = $1")
        .bind(src)
        .execute(&w.db.pool)
        .await?;
    assert_eq!(done.rows_affected(), 1);
    Ok(())
}

/// The trend of the steps over every day on record, by the profile's slug and by its handle. Each answer
/// must hold the numbers of `days` (days ago, value, samples; oldest first) and of no other day.
async fn assert_step_trend(w: &World, days: &[(i64, f64, i64)], hidden: Option<&str>) -> R {
    let token = w.tok().await?;
    let handle = w.handle(&token, "alex").await?;
    let c = w.connect_real(&token).await?;
    let Some(first) = days.first() else {
        anyhow::bail!("a trend of no day");
    };
    let min = days.iter().map(|d| d.1).fold(f64::INFINITY, f64::min);
    let max = days.iter().map(|d| d.1).fold(f64::NEG_INFINITY, f64::max);
    // a window "all" starts on the first day the caller may see
    let coverage = (100.0 * days.len() as f64 / (first.0 + 1) as f64).round();
    let start = |d: NaiveDate, resolution: &str| match resolution {
        "week" => d - Duration::days(i64::from(d.weekday().num_days_from_monday())),
        "month" => d - Duration::days(i64::from(d.day0())),
        _ => d,
    };
    for profile in ["alex", handle.as_str()] {
        for asked in ["auto", "day", "week", "month"] {
            let resolution = if asked == "auto" { "day" } else { asked };
            // (start, day totals, samples) of each bucket
            let mut buckets: Vec<(NaiveDate, Vec<f64>, i64)> = Vec::new();
            for (ago, value, n) in days {
                let k = start(day(*ago), resolution);
                match buckets.last_mut() {
                    Some(b) if b.0 == k => {
                        b.1.push(*value);
                        b.2 += n;
                    }
                    _ => buckets.push((k, vec![*value], *n)),
                }
            }
            let want: Vec<Value> = buckets
                .iter()
                .map(|(k, v, n)| {
                    let mean = (v.iter().sum::<f64>() / v.len() as f64 * 100.0).round() / 100.0;
                    let low = v.iter().copied().fold(f64::INFINITY, f64::min);
                    let high = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    json!([k.to_string(), mean, low, high, n])
                })
                .collect();
            let r = c
                .call(
                    "get_trend",
                    json!({"profile": profile, "code": "steps", "window": "all", "resolution": asked,
                           "as_of": day(0).to_string()}),
                )
                .await?;
            assert!(!r.is_error, "{}", r.raw);
            let (data, case) = (&r.sc["data"], format!("{profile}, {asked}: {}", r.sc));
            let shown: Vec<Value> = data["points"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| {
                    json!([
                        p["date"],
                        p["value"].as_f64(),
                        p["min"].as_f64(),
                        p["max"].as_f64(),
                        p["n"]
                    ])
                })
                .collect();
            assert_eq!(shown, want, "{case}");
            assert_eq!(data["resolution"], resolution, "{case}");
            assert_eq!(data["coverage_pct"].as_f64(), Some(coverage), "{case}");
            let stats = &data["stats"];
            assert_eq!(stats["n"], buckets.len(), "{case}");
            assert_eq!(stats["min"].as_f64(), Some(min), "{case}");
            assert_eq!(stats["max"].as_f64(), Some(max), "{case}");
            assert_eq!(
                stats["first"],
                json!(buckets.first().map(|b| b.0.to_string())),
                "{case}"
            );
            assert_eq!(stats["last"], json!(buckets.last().map(|b| b.0.to_string())), "{case}");
            if resolution == "day" {
                // 7000 after 6000
                assert_eq!(stats["last_vs_previous_pct"].as_f64(), Some(17.0), "{case}");
                if days.len() == 4 {
                    // five of the six pairs rise and one is level; the median slope is 1000 steps a day
                    assert_eq!(stats["trend"], "no significant trend", "{case}");
                    assert_eq!(stats["mk_z"].as_f64(), Some(1.36), "{case}");
                    assert_eq!(stats["slope_per_year"].as_f64(), Some(365_250.0), "{case}");
                } else {
                    assert_eq!(stats["trend"], "not enough points", "{case}");
                    assert!(stats.get("slope_per_year").is_none(), "{case}");
                }
            }
            if let Some(hidden) = hidden {
                assert!(!dumps(&r.raw).contains(hidden), "{case}");
            }
        }
    }
    Ok(())
}

const EVERY_STEP_DAY: [(i64, f64, i64); 4] = [(5, 4000.0, 1), (4, 6000.0, 2), (3, 6000.0, 1), (2, 7000.0, 1)];

/// While the caller may see every export, each number of a trend counts every day.
#[tokio::test]
async fn a_trend_counts_every_day_while_all_exports_are_visible() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    assert_step_trend(&w, &EVERY_STEP_DAY, None).await
}

/// The statistics, the coverage and the week means of a trend read no day that rests on a hidden export
/// (issue 609). A hidden day's value could otherwise be worked out from them.
#[tokio::test]
async fn a_trend_computes_nothing_from_a_day_that_rests_on_a_hidden_export() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    detach(&w, "src_cite_export_a").await?;
    assert_step_trend(&w, &EVERY_STEP_DAY[2..], Some("src_cite_export_a")).await
}

/// The device names of the "one source only" limitation: the one shown and the ones left out.
fn hrv_devices(env: &Value) -> Vec<String> {
    let notes = env["limitations"].as_array().into_iter().flatten();
    notes
        .filter(|l| l.get("shown").is_some())
        .flat_map(|l| {
            std::iter::once(&l["shown"])
                .chain(l["left_out"].as_array().into_iter().flatten())
                .map(|n| n["text"].as_str().unwrap_or_default().to_string())
        })
        .collect()
}

/// The export hidden before a round, the days shown (days ago), their value and the devices named.
type HrvRound = (Option<&'static str>, Vec<i64>, f64, Vec<&'static str>);

/// Heart-rate variability comes from one device. Days that rest on a hidden export count neither toward
/// the choice of the device nor in the sentence that names the devices (issue 609): the agent gets the
/// other device's days, not an empty series.
#[tokio::test]
async fn a_hidden_export_does_not_choose_the_hrv_device() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut ids: Vec<i16> = Vec::new();
    // two devices of the same rank, so the one with more days is shown
    for (provider, device) in [("apple_health", "Ring One"), ("gadgetbridge", "Band Two")] {
        ids.push(
            sqlx::query_scalar(
                "insert into wearable_source (profile_id, provider, device) values ($1, $2, $3) returning id",
            )
            .bind(pid)
            .bind(provider)
            .bind(device)
            .fetch_one(&w.db.pool)
            .await?,
        );
    }
    let a = export(&w, "src_cite_export_a", 60).await?;
    let b = export(&w, "src_cite_export_b", 1).await?;
    for ago in 3..=6 {
        sample(&w, ids[0], "hrv_rmssd", at(day(ago), 12)?, None, 40.0, Some(a)).await?;
    }
    sample(&w, ids[0], "hrv_rmssd", at(day(2), 12)?, None, 40.0, Some(b)).await?;
    for ago in 4..=6 {
        sample(&w, ids[1], "hrv_rmssd", at(day(ago), 12)?, None, 60.0, None).await?;
    }
    let mut conn = w.conn().await?;
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut conn, pid, None, None).await?;
    drop(conn);

    let rounds: [HrvRound; 3] = [
        (None, vec![2, 3, 4, 5, 6], 40.0, vec!["Ring One", "Band Two"]),
        // the ring keeps one day, the band has three
        (
            Some("src_cite_export_a"),
            vec![4, 5, 6],
            60.0,
            vec!["Band Two", "Ring One"],
        ),
        // the ring keeps no day, so nothing was left out
        (Some("src_cite_export_b"), vec![4, 5, 6], 60.0, vec![]),
    ];
    for (hide, days, value, devices) in rounds {
        if let Some(src) = hide {
            detach(&w, src).await?;
        }
        // its own token: one token may not make the calls of all rounds in a row
        let token = w.tok().await?;
        let handle = w.handle(&token, "alex").await?;
        let c = w.connect_real(&token).await?;
        let want: Vec<Value> = days.iter().map(|d| json!([day(*d).to_string(), value])).collect();
        let (from, to) = (day(9).to_string(), day(0).to_string());
        for profile in ["alex", handle.as_str()] {
            for (tool, list, newest_only, args) in [
                (
                    "get_trend",
                    "points",
                    false,
                    json!({"profile": profile, "code": "hrv_rmssd", "window": "all", "resolution": "day"}),
                ),
                (
                    "search_observations",
                    "results",
                    false,
                    json!({"profile": profile, "query": "hrv_rmssd", "category": "wearable", "detail": "full",
                           "from": from, "to": to}),
                ),
                (
                    "search_observations",
                    "results",
                    true,
                    json!({"profile": profile, "query": "hrv_rmssd", "category": "wearable",
                           "from": from, "to": to}),
                ),
                (
                    "get_wearables",
                    "items",
                    false,
                    json!({"profile": profile, "view": "series", "metric": "hrv_rmssd", "from": from, "to": to}),
                ),
                (
                    "get_wearables",
                    "items",
                    true,
                    json!({"profile": profile, "metric": "hrv_rmssd", "from": from, "to": to}),
                ),
            ] {
                let r = c.call(tool, args.clone()).await?;
                assert!(!r.is_error, "{}", r.raw);
                let case = format!("{tool} {args}, hidden {hide:?}: {}", r.sc);
                let mut shown: Vec<Value> = r.sc["data"][list]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| json!([p["date"], p["value"].as_f64()]))
                    .collect();
                // the trend lists its days oldest first
                shown.sort_by_key(|p| std::cmp::Reverse(p[0].to_string()));
                assert_eq!(shown, want[..if newest_only { 1 } else { want.len() }], "{case}");
                assert_eq!(hrv_devices(&r.sc), devices, "{case}");
                if let Some(src) = hide {
                    assert!(!dumps(&r.raw).contains(src), "{case}");
                }
            }
        }
    }
    Ok(())
}

/// Ask before the profile has any wearable day, with visible days, and with the same days all hidden. Only
/// the visible days may change what each caller is told (issue 609).
async fn assert_hidden_days_leave_no_trace(callers: &[&[&str]], asked: &[(&str, Value)]) -> R {
    let w = world().await?;
    let mut clients = Vec::new();
    for missing in callers {
        clients.push(w.connect_real(&w.tok_scopes(without(missing)).await?).await?);
    }
    let mut told: Vec<Vec<Value>> = Vec::new();
    for round in 0..3 {
        if round == 1 {
            let (watch, a, b) = seed(&w).await?;
            // two devices with heart-rate variability, so that a visible answer names one as left out
            let ring: i16 = sqlx::query_scalar(
                "insert into wearable_source (profile_id, provider, device) \
                 values ($1, 'apple_health', 'Ring One') returning id",
            )
            .bind(w.pid("alex"))
            .fetch_one(&w.db.pool)
            .await?;
            sample(&w, watch, "hrv_rmssd", at(day(3), 12)?, None, 40.0, Some(b)).await?;
            sample(&w, ring, "hrv_rmssd", at(day(4), 12)?, None, 60.0, Some(a)).await?;
            let mut conn = w.conn().await?;
            ownhealth_ingest_structured::wearables::recompute_rollups(&mut conn, w.pid("alex"), None, None).await?;
        }
        if round == 2 {
            detach(&w, "src_cite_export_a").await?;
            detach(&w, "src_cite_export_b").await?;
        }
        let mut answers = Vec::new();
        for c in &clients {
            for (tool, args) in asked {
                let r = c.call(tool, args.clone()).await?;
                // without what differs from call to call
                answers.push(if r.is_error {
                    json!(["error", r.err()["code"]])
                } else {
                    json!([r.sc["data"], r.sc["limitations"], r.sc["withheld"]])
                });
            }
        }
        told.push(answers);
    }
    for (i, before) in told[0].iter().enumerate() {
        assert_ne!(before, &told[1][i], "visible days must change answer {i}");
        assert_eq!(before, &told[2][i], "hidden days must not change answer {i}");
    }
    Ok(())
}

#[tokio::test]
async fn get_trend_with_only_hidden_days_answers_as_if_there_were_none() -> R {
    let trend = |code: &str| json!({"profile": "alex", "code": code, "window": "all"});
    assert_hidden_days_leave_no_trace(
        &[&[], &["read:wearables"]],
        &[("get_trend", trend("steps")), ("get_trend", trend("hrv_rmssd"))],
    )
    .await
}

#[tokio::test]
async fn search_observations_with_only_hidden_days_answers_as_if_there_were_none() -> R {
    let (from, to) = (day(10).to_string(), day(0).to_string());
    assert_hidden_days_leave_no_trace(
        &[&[], &["read:wearables"]],
        &[
            ("search_observations", json!({"profile": "alex", "query": "steps"})),
            ("search_observations", json!({"profile": "alex", "query": "hrv_rmssd"})),
            (
                "search_observations",
                json!({"profile": "alex", "query": "steps", "detail": "full", "flagged_only": true,
                       "from": from, "to": to}),
            ),
        ],
    )
    .await
}

#[tokio::test]
async fn get_wearables_with_only_hidden_days_answers_as_if_there_were_none() -> R {
    let (from, to) = (day(10).to_string(), day(0).to_string());
    assert_hidden_days_leave_no_trace(
        &[&[]],
        &[
            (
                "get_wearables",
                json!({"profile": "alex", "view": "series", "metric": "hrv_rmssd", "from": from, "to": to}),
            ),
            (
                "get_wearables",
                json!({"profile": "alex", "view": "series", "metric": "steps", "from": from, "to": to}),
            ),
            ("get_wearables", json!({"profile": "alex", "from": from, "to": to})),
        ],
    )
    .await
}

/// The summary of `get_wearables` gives the newest day the caller may see, and its coverage counts only
/// such days (issue 609).
#[tokio::test]
async fn a_wearables_summary_reads_no_day_that_rests_on_a_hidden_export() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let (from, to) = (day(9).to_string(), day(0).to_string());
    let read = |view: &str| json!({"profile": "alex", "view": view, "metric": "steps", "from": from, "to": to});
    for (newest, shown_days) in [(2, 4), (5, 1)] {
        let series = c.call("get_wearables", read("series")).await?.ok();
        let covered: Vec<f64> = series["data"]["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["coverage"].as_f64())
            .collect();
        assert_eq!(covered.len(), shown_days, "{series}");
        let summary = c.call("get_wearables", read("summary")).await?.ok();
        let item = &summary["data"]["items"][0];
        assert_eq!(item["date"], json!(day(newest).to_string()), "{summary}");
        // percent of the ten days asked for; the series rounds each day to three decimals
        let want = covered.iter().sum::<f64>() * 10.0;
        let got = item["coverage_pct"].as_f64().unwrap_or(f64::NAN);
        assert!((got - want).abs() < 0.11, "{got} is not {want}: {summary}");
        // the second round: export B, which the three newest days cite, is hidden
        detach(&w, "src_cite_export_b").await?;
    }
    Ok(())
}

/// The brief search gives the newest day the caller may see, not an empty answer, and flagged_only counts
/// only the days the caller may see (issue 609).
#[tokio::test]
async fn a_brief_search_passes_over_a_newest_day_that_rests_on_a_hidden_export() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    let token = w.tok().await?;
    let handle = w.handle(&token, "alex").await?;
    let c = w.connect_real(&token).await?;
    let left_out = |n: usize| format!("{n} matching results in this window carry no flag");
    for (newest, days) in [
        (json!([day(2).to_string(), "src_cite_export_b", null]), 4),
        (json!([day(5).to_string(), "src_cite_export_a", null]), 1),
    ] {
        for profile in ["alex", handle.as_str()] {
            let search = |flagged_only: bool| json!({"profile": profile, "query": "steps", "category": "wearable", "flagged_only": flagged_only});
            let brief = c.call("search_observations", search(false)).await?;
            assert!(!brief.is_error, "{}", brief.raw);
            assert_eq!(step_days(&brief.sc, "results"), vec![newest.clone()], "{}", brief.sc);
            let flagged = c.call("search_observations", search(true)).await?;
            assert!(!flagged.is_error, "{}", flagged.raw);
            assert_eq!(flagged.sc["data"]["results"], json!([]), "{}", flagged.sc);
            assert!(
                flagged.sc["limitations"].to_string().contains(&left_out(days)),
                "{}",
                flagged.sc
            );
        }
        // the second round: export B, which the three newest days cite, is hidden
        detach(&w, "src_cite_export_b").await?;
    }
    Ok(())
}

/// The newest wearable day that list_profiles or the profiles resource gives for Alex:
/// with every export visible, with the newest three days hidden, and with every day hidden (issue 612).
async fn assert_newest_wearable_day(place: &str) -> R {
    for (hidden, newest) in [
        (vec![], json!(day(2).to_string())),
        (vec!["src_cite_export_b"], json!(day(5).to_string())),
        (vec!["src_cite_export_b", "src_cite_export_a"], Value::Null),
    ] {
        let w = world().await?;
        let _ = seed(&w).await?;
        for src in &hidden {
            detach(&w, src).await?;
        }
        let token = w.tok().await?;
        let c = w.connect_real(&token).await?;
        let day = match place {
            "list_profiles" => {
                let env = c.call("list_profiles", json!({})).await?.ok();
                // the token reads one profile
                env["data"]["profiles"][0]["freshness"]["wearables"].clone()
            }
            _ => {
                let read: Value = serde_json::from_str(&c.read_text("ownhealth://profiles").await?)?;
                let rows = read["profiles"].as_array().cloned().unwrap_or_default();
                let row = rows.into_iter().find(|p| p["slug"] == "alex");
                row.ok_or_else(|| anyhow::anyhow!("no row for Alex: {read}"))?["data_freshness"]["wearables"].clone()
            }
        };
        assert_eq!(day, newest, "{place}, hidden: {hidden:?}");
    }
    Ok(())
}

#[tokio::test]
async fn list_profiles_gives_no_date_of_a_hidden_wearable_day() -> R {
    assert_newest_wearable_day("list_profiles").await
}

#[tokio::test]
async fn the_profiles_resource_gives_no_date_of_a_hidden_wearable_day() -> R {
    assert_newest_wearable_day("resource").await
}

/// A day that two exports share is not counted when one of them is foreign to the profile, even when the
/// other hides it for a reason that is counted.
#[tokio::test]
async fn a_day_with_a_sensitive_and_a_foreign_export_is_not_counted() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    let pid = w.pid("alex");
    // a sensitive result that cites export A
    let result = obs(
        "Synthetic marker",
        "3",
        None,
        "synthetic_marker",
        None,
        &day(5).to_string(),
    )
    .sensitive("reproductive")
    .model(pid)?;
    let cited = SrcRef::Id("src_cite_export_a".into());
    commit_observation(&mut *w.conn().await?, &result, &cited, CommitOptions::new("person")).await?;
    let (from, to) = (day(9).to_string(), day(0).to_string());
    // day 5 rests on export A alone, day 4 on both
    for (counted, shown) in [(2, vec![day(2), day(3)]), (1, vec![])] {
        let token = w.tok_scopes(without(&["read:sensitive"])).await?;
        let c = w.connect_real(&token).await?;
        for (tool, list, args) in [
            (
                "get_trend",
                "points",
                json!({"profile": "alex", "code": "steps", "window": "all", "resolution": "day"}),
            ),
            (
                "search_observations",
                "results",
                json!({"profile": "alex", "query": "steps", "category": "wearable", "detail": "full",
                       "from": from, "to": to}),
            ),
            (
                "get_wearables",
                "items",
                json!({"profile": "alex", "view": "series", "metric": "steps", "from": from, "to": to}),
            ),
        ] {
            let env = c.call(tool, args).await?.ok();
            let mut days: Vec<String> = cited_days(&env, list);
            days.sort_by(|a, b| b.cmp(a));
            let want: Vec<String> = shown.iter().map(ToString::to_string).collect();
            assert_eq!(days, want, "{tool}: {env}");
            assert_eq!(env["withheld"]["sensitive"], json!(counted), "{tool}: {env}");
        }
        // the second round: export B, which day 4 also rests on, is hidden
        detach(&w, "src_cite_export_b").await?;
    }
    Ok(())
}

fn cited_days(env: &Value, list: &str) -> Vec<String> {
    cited(env, list).into_iter().map(|(date, _)| date).collect()
}

/// Nothing in an answer is computed from a result whose source the caller may not see: not the statistics,
/// the coverage, the codes or the group a name finds. Each answer is the one of a profile without the result.
#[tokio::test]
async fn a_result_with_a_hidden_source_leaves_no_trace_in_an_answer() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    // hidden days of the same name, so that the trend of the blood pressure falls back to the results
    let (watch, a, _) = seed(&w).await?;
    sample(&w, watch, "bp_systolic", at(day(5), 9)?, None, 131.0, Some(a)).await?;
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut *w.conn().await?, pid, None, None).await?;
    detach(&w, "src_cite_export_a").await?;
    let pressure = |value: &str, ago: i64| {
        obs(
            "Systolic",
            value,
            Some("mm[Hg]"),
            "bp_systolic",
            None,
            &day(ago).to_string(),
        )
        .category("vital-signs")
    };
    let marker = |value: &str, ago: i64| {
        obs(
            "Synthetic marker",
            value,
            Some("mg/dL"),
            "synthetic_marker",
            None,
            &day(ago).to_string(),
        )
    };
    let ask = async |c: &Client, code: &str| -> anyhow::Result<Vec<(String, Value)>> {
        let mut told = Vec::new();
        for (tool, args) in [
            (
                "get_trend",
                json!({"profile": "alex", "code": code, "window": "all", "resolution": "raw"}),
            ),
            (
                "get_trend",
                json!({"profile": "alex", "code": code, "window": "all", "resolution": "month"}),
            ),
            ("search_observations", json!({"profile": "alex", "query": code})),
            (
                "search_observations",
                json!({"profile": "alex", "query": code, "flagged_only": true}),
            ),
        ] {
            let env = c.call(tool, args.clone()).await?.ok();
            let answer = json!([env["data"], env["limitations"], env["withheld"]]);
            told.push((format!("{tool} {args}"), answer));
        }
        Ok(told)
    };
    for code in ["bp_systolic", "synthetic_marker"] {
        let result = |value: &str, ago: i64| match code {
            "bp_systolic" => pressure(value, ago),
            _ => marker(value, ago),
        };
        // the first round without a visible result, the second with one
        for visible in [false, true] {
            if visible {
                add_obs(&mut *w.conn().await?, pid, result("118", 40), None).await?;
            }
            // one token for the three answers of a round: a handle in an answer belongs to its token
            let scopes = without(&["read:wearables", "read:sensitive"]);
            let c = w.connect_real(&w.tok_scopes(scopes).await?).await?;
            let before = ask(&c, code).await?;
            let ago = if visible { 20 } else { 30 };
            let mut added = Vec::new();
            for hidden in [result("137", ago), result("142", ago).sensitive("reproductive")] {
                added.push(add_obs(&mut *w.conn().await?, pid, hidden, None).await?);
            }
            let shown = ask(&c, code).await?;
            for src in &added {
                detach(&w, src).await?;
            }
            let after = ask(&c, code).await?;
            for ((before, shown), after) in before.iter().zip(&shown).zip(&after) {
                assert_ne!(before, shown, "a visible result changes the answer");
                assert_eq!(before, after, "a hidden result does not");
            }
        }
    }
    Ok(())
}

/// Two devices have the same date. One day rests on a foreign export and the other on a sensitive one: the
/// date is counted once for the sensitive one, whichever device the store lists first.
#[tokio::test]
async fn a_foreign_day_does_not_hide_the_count_of_another_device() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut devices: Vec<i16> = Vec::new();
    for device in ["Watch One", "Watch Two"] {
        devices.push(
            sqlx::query_scalar(
                "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', $2) \
                 returning id",
            )
            .bind(pid)
            .bind(device)
            .fetch_one(&w.db.pool)
            .await?,
        );
    }
    let sensitive = export(&w, "src_cite_export_a", 60).await?;
    let foreign = export(&w, "src_cite_export_b", 1).await?;
    let result = obs(
        "Synthetic marker",
        "3",
        None,
        "synthetic_marker",
        None,
        &day(5).to_string(),
    )
    .sensitive("reproductive")
    .model(pid)?;
    let cited = SrcRef::Id("src_cite_export_a".into());
    commit_observation(&mut *w.conn().await?, &result, &cited, CommitOptions::new("person")).await?;
    for (ago, first, second) in [(5, foreign, sensitive), (4, sensitive, foreign)] {
        sample(&w, devices[0], "steps", at(day(ago), 12)?, None, 4000.0, Some(first)).await?;
        sample(&w, devices[1], "steps", at(day(ago), 12)?, None, 5000.0, Some(second)).await?;
    }
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut *w.conn().await?, pid, None, None).await?;
    detach(&w, "src_cite_export_b").await?;
    let c = w
        .connect_real(&w.tok_scopes(without(&["read:sensitive"])).await?)
        .await?;
    let args = json!({"profile": "alex", "view": "series", "metric": "steps",
                      "from": day(9).to_string(), "to": day(0).to_string()});
    let env = c.call("get_wearables", args).await?.ok();
    assert_eq!(env["data"]["items"], json!([]), "{env}");
    assert_eq!(env["withheld"]["sensitive"], json!(2), "{env}");
    Ok(())
}

/// The date is the one of the day as the person lived it. West of Greenwich the last hours of a day are
/// already on the next date in UTC. A hidden import must not change which of the two an agent is given.
#[tokio::test]
async fn the_newest_wearable_day_is_the_persons_day_with_and_without_a_hidden_import() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    w.exec("update wearable_sample set tz_offset_min = -300, t = t + interval '13 hours', t_end = t_end + interval '13 hours'")
        .await?;
    let pid = w.pid("alex");
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut *w.conn().await?, pid, None, None).await?;
    let hours_on_the_next_date: i64 = sqlx::query_scalar(
        "select count(*) from wearable_rollup where profile_id = $1 and bucket = 'hour' and t >= $2",
    )
    .bind(pid)
    .bind(at(day(1), 0)?)
    .fetch_one(&w.db.pool)
    .await?;
    assert_eq!(hours_on_the_next_date, 1);
    // the second round: an import that no day rests on is hidden
    for round in 0..2 {
        let c = w.connect_real(&w.tok().await?).await?;
        let list = c.call("list_profiles", json!({})).await?.ok();
        let given = &list["data"]["profiles"][0]["freshness"]["wearables"];
        assert_eq!(given, &json!(day(2).to_string()), "round {round}");
        let read: Value = serde_json::from_str(&c.read_text("ownhealth://profiles").await?)?;
        let row = read["profiles"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["slug"] == "alex");
        let given = row.map(|p| &p["data_freshness"]["wearables"]);
        assert_eq!(given, Some(&json!(day(2).to_string())), "round {round}");
        if round == 0 {
            let _ = export(&w, "src_cite_export_c", 90).await?;
            detach(&w, "src_cite_export_c").await?;
        }
    }
    Ok(())
}

/// The same date without any hidden import, for a person west and east of Greenwich. Each measurement of the
/// newest day is made on that day by the person's own clock, whatever the date is in UTC.
#[tokio::test]
async fn the_newest_wearable_day_follows_the_persons_clock_west_and_east() -> R {
    // minutes from UTC, how far the noon samples of `seed` move, and the date of the newest one in UTC
    for (case, offset, shift, utc_date) in [
        ("west, 20:00", -300, "13 hours", day(1)),
        ("east, 20:00", 600, "-2 hours", day(2)),
        ("east, 05:00", 600, "-17 hours", day(3)),
    ] {
        let w = world().await?;
        let _ = seed(&w).await?;
        w.exec(&format!(
            "update wearable_sample set tz_offset_min = {offset}, t = t + interval '{shift}', \
             t_end = t_end + interval '{shift}'"
        ))
        .await?;
        let pid = w.pid("alex");
        ownhealth_ingest_structured::wearables::recompute_rollups(&mut *w.conn().await?, pid, None, None).await?;
        let newest: DateTime<Utc> = sqlx::query_scalar("select max(t) from wearable_sample where profile_id = $1")
            .bind(pid)
            .fetch_one(&w.db.pool)
            .await?;
        assert_eq!(newest.date_naive(), utc_date, "{case}");
        let c = w.connect_real(&w.tok().await?).await?;
        let list = c.call("list_profiles", json!({})).await?.ok();
        let given = &list["data"]["profiles"][0]["freshness"]["wearables"];
        assert_eq!(given, &json!(day(2).to_string()), "{case}");
    }
    Ok(())
}

/// East of Greenwich a new day begins while the date in UTC is still the one before. It counts from its first hour,
/// and a day that has not begun by the person's clock does not count. The cutoff of the call is fixed at 20:00 UTC,
/// as it is for a later page: what is on a day that had begun by then may arrive after it.
#[tokio::test]
async fn the_newest_wearable_day_is_one_that_has_begun_at_the_cutoff() -> R {
    // minutes from UTC, the samples as (metric, start, end) with (days ago, hour) in UTC, and the newest day
    let (steps, sleep) = ("steps", "sleep_asleep");
    for (case, offset, samples, newest) in [
        (
            "east, already the next day",
            600,
            vec![(steps, (-1, 19), None)],
            day(-2),
        ),
        (
            "east, woken on the next day",
            600,
            vec![(sleep, (-1, 10), Some((-1, 19)))],
            day(-2),
        ),
        (
            "east, asleep since before midnight",
            300,
            vec![
                (steps, (-1, 12), None),
                (sleep, (-1, 18), Some((-1, 19))),
                (sleep, (-1, 19), Some((-1, 22))),
            ],
            day(-2),
        ),
        (
            "east, the next day comes later",
            60,
            vec![(steps, (-1, 12), None), (steps, (-2, 8), None)],
            day(-1),
        ),
        (
            "east, the clocks change on the day after",
            180,
            vec![(steps, (-1, 12), None), (steps, (-2, 8), None), (steps, (-3, 2), None)],
            day(-1),
        ),
        (
            "Greenwich, the next day comes later",
            0,
            vec![(steps, (-1, 12), None), (steps, (-2, 8), None)],
            day(-1),
        ),
        (
            "west, the next day comes later",
            -300,
            vec![(steps, (-1, 12), None), (steps, (-2, 13), None)],
            day(-1),
        ),
        (
            "a total that ends at midnight",
            0,
            vec![(steps, (-1, 0), Some((-2, 0))), (steps, (-2, 8), None)],
            day(-1),
        ),
        (
            "a night that ends later",
            0,
            vec![(steps, (-1, 12), None), (sleep, (-1, 19), Some((-2, 3)))],
            day(-1),
        ),
    ] {
        let w = world().await?;
        let pid = w.pid("alex");
        let sid: i16 = sqlx::query_scalar(
            "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', 'Apple Watch') \
             returning id",
        )
        .bind(pid)
        .fetch_one(&w.db.pool)
        .await?;
        let doc = export(&w, "src_cite_export_a", 1).await?;
        for (metric, start, end) in samples {
            let end = end.map(|(ago, hour)| at(day(ago), hour)).transpose()?;
            sample(&w, sid, metric, at(day(start.0), start.1)?, end, 400.0, Some(doc)).await?;
        }
        // the clocks go forward an hour on the second day after the cutoff
        w.exec(&format!(
            "update wearable_sample set tz_offset_min = {offset} + case when t >= '{}T00:00:00Z' then 60 else 0 end",
            day(-3)
        ))
        .await?;
        ownhealth_ingest_structured::wearables::recompute_rollups(&mut *w.conn().await?, pid, None, None).await?;
        sqlx::query(
            "insert into stamp_floor (backend, newest) values (pg_backend_pid(), $1) \
             on conflict (backend) do update set newest = excluded.newest",
        )
        .bind(at(day(-1), 20)?)
        .execute(&w.db.pool)
        .await?;
        // the second round: an import that no day rests on is hidden
        for round in 0..2 {
            let c = w.connect_real(&w.tok().await?).await?;
            let list = c.call("list_profiles", json!({})).await?.ok();
            let given = &list["data"]["profiles"][0]["freshness"]["wearables"];
            assert_eq!(given, &json!(newest.to_string()), "{case}, round {round}");
            if round == 0 {
                let _ = export(&w, "src_cite_export_c", 90).await?;
                detach(&w, "src_cite_export_c").await?;
            }
        }
    }
    Ok(())
}

/// Two devices at the cutoff of 20:00 UTC: on the watch, ten hours east, the next day has begun, on the band in UTC it
/// has not. The band's data of the next day arrives after the cutoff. With one of the watch's two imports hidden, its
/// next day is left out, and the clock of its other import does not let in the band's.
#[tokio::test]
async fn a_hidden_import_lends_its_clock_to_no_other_device() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut ids: Vec<i16> = Vec::new();
    for (provider, device) in [("apple_health", "Watch One"), ("gadgetbridge", "Band Two")] {
        ids.push(
            sqlx::query_scalar(
                "insert into wearable_source (profile_id, provider, device) values ($1, $2, $3) returning id",
            )
            .bind(pid)
            .bind(provider)
            .bind(device)
            .fetch_one(&w.db.pool)
            .await?,
        );
    }
    let doc = export(&w, "src_cite_export_a", 1).await?;
    sample(&w, ids[0], "steps", at(day(-1), 19)?, None, 400.0, Some(doc)).await?;
    let visible = export(&w, "src_cite_export_b", 5).await?;
    sample(&w, ids[0], "steps", at(day(-1), 18)?, None, 300.0, Some(visible)).await?;
    w.exec("update wearable_sample set tz_offset_min = 600").await?;
    sample(&w, ids[1], "steps", at(day(-1), 12)?, None, 500.0, None).await?;
    sample(&w, ids[1], "steps", at(day(-2), 8)?, None, 600.0, None).await?;
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut *w.conn().await?, pid, None, None).await?;
    sqlx::query(
        "insert into stamp_floor (backend, newest) values (pg_backend_pid(), $1) \
         on conflict (backend) do update set newest = excluded.newest",
    )
    .bind(at(day(-1), 20)?)
    .execute(&w.db.pool)
    .await?;
    for (hidden, newest) in [(false, day(-2)), (true, day(-1))] {
        if hidden {
            detach(&w, "src_cite_export_a").await?;
        }
        let c = w.connect_real(&w.tok().await?).await?;
        let list = c.call("list_profiles", json!({})).await?.ok();
        let given = &list["data"]["profiles"][0]["freshness"]["wearables"];
        assert_eq!(given, &json!(newest.to_string()), "hidden: {hidden}");
    }
    Ok(())
}

/// Imports of one watch, in different time zones, at the cutoff of 20:00 UTC. The newest one is hidden. The clock of
/// its samples does not count, and every other sample keeps its own: the whole answer is the one from before that
/// import.
#[tokio::test]
async fn a_hidden_import_lends_its_clock_to_no_other_import_of_the_device() -> R {
    let (steps, hr, sleep) = ("steps", "hr", "sleep_asleep");
    // the samples as (metric, start and end in minutes from the cutoff, minutes from UTC, whether the visible import
    // brought it), and the one of the hidden import, if it has any, as (start, minutes from UTC, with its document)
    let (mut expected, mut given) = (Vec::new(), Vec::new());
    for (case, samples, hidden_sample, newest) in [
        (
            "the next day has begun, no other day",
            vec![(steps, -10, None, 300, true)],
            Some((-1, 180, true)),
            day(-2),
        ),
        (
            "the next day has begun, another metric today",
            vec![(steps, -10, None, 300, true), (hr, -480, None, 300, true)],
            Some((-1, 180, true)),
            day(-2),
        ),
        (
            "the next day has not begun, another metric today",
            vec![(steps, 720, None, 180, true), (hr, -480, None, 180, true)],
            Some((-70, 300, true)),
            day(-1),
        ),
        (
            "a hidden sample without a document",
            vec![(steps, -10, None, 300, true)],
            Some((-1, 180, false)),
            day(-2),
        ),
        (
            "a sample without a document on a day of the visible import",
            vec![(steps, -10, None, 300, false), (steps, 720, None, 180, true)],
            None,
            day(-2),
        ),
        (
            "the same for a night that ends on the next day",
            vec![(sleep, -30, Some(-10), 245, false), (sleep, 60, Some(120), 180, true)],
            None,
            day(-2),
        ),
    ] {
        let w = world().await?;
        let pid = w.pid("alex");
        let sid: i16 = sqlx::query_scalar(
            "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', 'Apple Watch') \
             returning id",
        )
        .bind(pid)
        .fetch_one(&w.db.pool)
        .await?;
        let cutoff = at(day(-1), 20)?;
        let doc = export(&w, "src_cite_export_a", 90).await?;
        // each sample has its own value, which finds it again for its clock
        for ((metric, start, end, zone, has_document), value) in samples.into_iter().zip(80_u8..) {
            let (t, t_end) = (
                cutoff + Duration::minutes(start),
                end.map(|m| cutoff + Duration::minutes(m)),
            );
            sample(&w, sid, metric, t, t_end, f32::from(value), has_document.then_some(doc)).await?;
            w.exec(&format!(
                "update wearable_sample set tz_offset_min = {zone} where v = {value}"
            ))
            .await?;
        }
        ownhealth_ingest_structured::wearables::recompute_rollups(&mut *w.conn().await?, pid, None, None).await?;
        sqlx::query(
            "insert into stamp_floor (backend, newest) values (pg_backend_pid(), $1) \
             on conflict (backend) do update set newest = excluded.newest",
        )
        .bind(cutoff)
        .execute(&w.db.pool)
        .await?;
        // one token for both answers: a handle in an answer belongs to its token
        let c = w.connect_real(&w.tok().await?).await?;
        let mut before = c.call("list_profiles", json!({})).await?.ok();
        let date = &before["data"]["profiles"][0]["freshness"]["wearables"];
        assert_eq!(date, &json!(newest.to_string()), "{case}, before the hidden import");

        let doc = export(&w, "src_cite_export_b", 1).await?;
        if let Some((start, zone, has_document)) = hidden_sample {
            let t = cutoff + Duration::minutes(start);
            sample(&w, sid, steps, t, None, 90.0, has_document.then_some(doc)).await?;
            w.exec(&format!(
                "update wearable_sample set tz_offset_min = {zone} where v = 90"
            ))
            .await?;
        }
        ownhealth_ingest_structured::wearables::recompute_rollups(&mut *w.conn().await?, pid, None, None).await?;
        detach(&w, "src_cite_export_b").await?;
        let mut after = c.call("list_profiles", json!({})).await?.ok();
        for answer in [&mut before, &mut after] {
            answer["generated_at"] = Value::Null;
        }
        expected.push((case, before));
        given.push((case, after));
    }
    assert_eq!(given, expected, "a hidden import changes nothing");
    Ok(())
}
