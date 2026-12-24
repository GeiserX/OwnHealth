//! Apple Health days cite the exports that supplied their samples (issue #222). An import skips
//! samples it already has, so unchanged samples keep their first export. A day without an import
//! citation falls back to the newest export.

mod common;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

fn day(ago: i64) -> NaiveDate {
    today() - Duration::days(ago)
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
               "from": day(10).to_string(), "to": today().to_string()})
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
            json!({"profile": "alex", "metric": "steps", "from": day(10).to_string(), "to": today().to_string()}),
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
               "from": day(10).to_string(), "to": today().to_string()})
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
                   "from": day(10).to_string(), "to": today().to_string()}),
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
    let (from, to) = (day(10).to_string(), today().to_string());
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
/// must hold statistics of `days` (days ago, value; oldest first) and of no other day.
async fn assert_step_trend(w: &World, days: &[(i64, f64)], samples: i64, hidden: Option<&str>) -> R {
    let token = w.tok().await?;
    let handle = w.handle(&token, "alex").await?;
    let c = w.connect_real(&token).await?;
    let (Some(first), Some(last)) = (days.first(), days.last()) else {
        anyhow::bail!("a trend of no day");
    };
    let min = days.iter().map(|d| d.1).fold(f64::INFINITY, f64::min);
    let max = days.iter().map(|d| d.1).fold(f64::NEG_INFINITY, f64::max);
    // a window "all" starts on the first day the caller may see
    let coverage = (100.0 * days.len() as f64 / (first.0 + 1) as f64).round();
    for profile in ["alex", handle.as_str()] {
        for resolution in ["auto", "day", "week"] {
            let r = c
                .call(
                    "get_trend",
                    json!({"profile": profile, "code": "steps", "window": "all", "resolution": resolution}),
                )
                .await?;
            assert!(!r.is_error, "{}", r.raw);
            let (data, case) = (&r.sc["data"], format!("{profile}, {resolution}: {}", r.sc));
            let points = data["points"].as_array().cloned().unwrap_or_default();
            assert_eq!(data["stats"]["min"], min, "{case}");
            assert_eq!(data["stats"]["max"], max, "{case}");
            assert_eq!(data["stats"]["n"], points.len(), "{case}");
            assert_eq!(data["coverage_pct"], coverage, "{case}");
            assert_eq!(
                points.iter().filter_map(|p| p["n"].as_i64()).sum::<i64>(),
                samples,
                "{case}"
            );
            if resolution != "week" {
                let shown: Vec<Value> = points.iter().map(|p| json!([p["date"], p["value"].as_f64()])).collect();
                let want: Vec<Value> = days.iter().map(|d| json!([day(d.0).to_string(), d.1])).collect();
                assert_eq!(shown, want, "{case}");
                assert_eq!(data["stats"]["first"], json!(day(first.0).to_string()), "{case}");
                assert_eq!(data["stats"]["last"], json!(day(last.0).to_string()), "{case}");
            }
            if let Some(hidden) = hidden {
                assert!(!dumps(&r.raw).contains(hidden), "{case}");
            }
        }
    }
    Ok(())
}

const EVERY_STEP_DAY: [(i64, f64); 4] = [(5, 4000.0), (4, 6000.0), (3, 6000.0), (2, 7000.0)];

/// While the caller may see every export, each number of a trend counts every day.
#[tokio::test]
async fn a_trend_counts_every_day_while_all_exports_are_visible() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    assert_step_trend(&w, &EVERY_STEP_DAY, 5, None).await
}

/// The statistics, the coverage and the week means of a trend read no day that rests on a hidden export
/// (issue 609). A hidden day's value could otherwise be worked out from them.
#[tokio::test]
async fn a_trend_computes_nothing_from_a_day_that_rests_on_a_hidden_export() -> R {
    let w = world().await?;
    let _ = seed(&w).await?;
    detach(&w, "src_cite_export_a").await?;
    assert_step_trend(&w, &EVERY_STEP_DAY[2..], 2, Some("src_cite_export_a")).await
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
