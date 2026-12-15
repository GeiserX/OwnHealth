//! One visible observation query: the groups a query names, the rows a caller sees, the counts it
//! may not, the resolution shown, the series and its statistics all come from the same rows read
//! once at the answer's as_of. Synthetic analytes only.

mod common;

use common::*;
use ownhealth_core::observations::retract_observation;
use serde_json::{Value, json};

fn arr(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn col(v: &Value, key: &str) -> Vec<Value> {
    arr(v).iter().map(|x| x[key].clone()).collect()
}

fn says(env: &Value, start: &str) -> bool {
    arr(&env["limitations"])
        .iter()
        .any(|l| l.as_str().is_some_and(|l| l.starts_with(start)))
}

async fn add(w: &World, o: Obs) -> anyhow::Result<String> {
    let mut c = w.conn().await?;
    add_obs(&mut c, w.pid("alex"), o, None).await
}

/// Synthetic rows are written now; an answer pinned to an earlier as_of reads only rows recorded by
/// then, so the test rows (groups `tw_*`) are dated as recorded long before.
async fn backdate(w: &World) -> R {
    w.exec(
        "alter table observation disable trigger user;
         update observation set recorded_at = '2001-01-01T00:00:00Z' where alias_group like 'tw\\_%';
         alter table observation enable trigger user;",
    )
    .await?;
    Ok(())
}

/// The fourth delta row: measured on 10 January 2026, after the as_of one call asks for.
async fn add_later(w: &World) -> anyhow::Result<String> {
    let src = add(
        w,
        obs(
            "Synthetic delta",
            "8",
            Some("mg/dL"),
            "tw_delta",
            Some("90004-4"),
            "2026-01-10",
        ),
    )
    .await?;
    backdate(w).await?;
    Ok(src)
}

async fn src_obs_id(w: &World, src: &str) -> anyhow::Result<uuid::Uuid> {
    Ok(sqlx::query_scalar("select id from observation where src_id = $1")
        .bind(src)
        .fetch_one(&w.db.pool)
        .await?)
}

async fn as_reported(w: &World) -> anyhow::Result<String> {
    w.token(Tok {
        units: "as_reported",
        ..Tok::default()
    })
    .await
}

#[tokio::test]
async fn a_name_that_matches_two_analytes_offers_them_instead_of_one_series() -> R {
    let w = world().await?;
    add(
        &w,
        obs(
            "Synthetic panel alpha",
            "100",
            Some("mg/dL"),
            "tw_alpha",
            Some("90011-1"),
            "2026-03-01",
        ),
    )
    .await?;
    add(
        &w,
        obs(
            "Synthetic panel beta",
            "50",
            Some("mg/dL"),
            "tw_beta",
            Some("90012-2"),
            "2026-03-02",
        ),
    )
    .await?;
    backdate(&w).await?;
    let c = w.connect_real(&as_reported(&w).await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Synthetic panel", "window": "all", "as_of": "2026-04-01"}),
        )
        .await?
        .ok();
    let d = &env["data"];
    assert_eq!(d["points"], json!([]), "{env}");
    assert_eq!(d["stats"]["n"], 0, "{env}");
    assert!(
        d.get("stats").and_then(|s| s.get("last_vs_previous_pct")).is_none(),
        "{env}"
    );
    assert_eq!(
        d["choices"],
        json!([{"code": "obs:tw_alpha", "codes": ["LOINC:90011-1"]}, {"code": "obs:tw_beta", "codes": ["LOINC:90012-2"]}]),
        "{env}"
    );
    assert!(says(&env, "This name matches more than one analyte"), "{env}");

    // one analyte read at two labs is still one series
    add(
        &w,
        obs(
            "Synthetic gamma",
            "4",
            Some("mg/dL"),
            "tw_gamma@lab_a",
            None,
            "2026-03-01",
        ),
    )
    .await?;
    add(
        &w,
        obs(
            "Synthetic gamma",
            "6",
            Some("mg/dL"),
            "tw_gamma@lab_b",
            None,
            "2026-03-05",
        ),
    )
    .await?;
    backdate(&w).await?;
    let one = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Synthetic gamma", "window": "all", "as_of": "2026-04-01"}),
        )
        .await?
        .ok();
    assert!(one["data"].get("choices").is_none(), "{one}");
    assert_eq!(arr(&one["data"]["points"]).len(), 2, "{one}");
    Ok(())
}

#[tokio::test]
async fn ambiguous_trend_choice_codes_resolve_for_every_lab_visibility() -> R {
    let w = world().await?;
    add(
        &w,
        obs(
            "Synthetic combo alpha",
            "10",
            Some("mg/dL"),
            "tw_combo_alpha@lab_a",
            None,
            "2026-03-01",
        )
        .category("vital-signs"),
    )
    .await?;
    add(
        &w,
        obs(
            "Synthetic combo alpha",
            "12",
            Some("mg/dL"),
            "tw_combo_alpha@lab_b",
            None,
            "2026-03-05",
        )
        .category("vital-signs"),
    )
    .await?;
    add(
        &w,
        obs(
            "Synthetic combo beta",
            "20",
            Some("mg/dL"),
            "tw_combo_beta@lab_a",
            None,
            "2026-03-02",
        )
        .category("vital-signs"),
    )
    .await?;
    backdate(&w).await?;

    // Every visibility level: lab-visible (full + read:labs), scope-hidden (read:vitals only),
    // and identity-hidden (pseudonymous). Each must get one choice per analyte (not per lab)
    // and resolve that choice back to every lab's points it may see.
    let readers = [
        (
            "lab_visible",
            Tok {
                units: "as_reported",
                ..Tok::default()
            },
            false,
        ),
        (
            "vitals_only",
            Tok {
                scopes: scopes(&["read:vitals"]),
                units: "as_reported",
                ..Tok::default()
            },
            true,
        ),
        (
            "pseudonymous",
            Tok {
                identity_mode: "pseudonymous",
                units: "as_reported",
                ..Tok::default()
            },
            true,
        ),
    ];

    for (label, tok, hide_labs) in readers {
        let c = w.connect_real(&w.token(tok).await?).await?;
        let amb = c
            .call(
                "get_trend",
                json!({"profile": "alex", "code": "Synthetic combo", "window": "all", "as_of": "2026-04-01"}),
            )
            .await?
            .ok();
        let choices = arr(&amb["data"]["choices"]);
        assert_eq!(choices.len(), 2, "{label}: expected 2 analyte choices, got {amb}");
        if hide_labs {
            let text = amb.to_string().to_lowercase();
            assert!(!text.contains("lab_a") && !text.contains("lab_b"), "{label}: {amb}");
        }
        let alpha_code = choices[0]["code"].as_str().expect("choice code string").to_string();
        let trend = c
            .call(
                "get_trend",
                json!({"profile": "alex", "code": alpha_code, "window": "all", "as_of": "2026-04-01"}),
            )
            .await?
            .ok();
        assert!(trend["data"].get("choices").is_none(), "{label}: {trend}");
        assert_eq!(
            arr(&trend["data"]["points"]).len(),
            2,
            "{label}: choice {alpha_code} should resolve both labs, got {trend}"
        );
        if hide_labs {
            let text = trend.to_string().to_lowercase();
            assert!(!text.contains("lab_a") && !text.contains("lab_b"), "{label}: {trend}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn sensitive_slug_match_does_not_hide_visible_printed_name_match() -> R {
    let w = world().await?;
    add(
        &w,
        obs(
            "Synthetic panel",
            "99",
            Some("mg/dL"),
            "synthetic_panel",
            None,
            "2026-03-01",
        )
        .sensitive("sexual_health"),
    )
    .await?;
    let public_src = add(
        &w,
        obs(
            "Synthetic panel public",
            "42",
            Some("mg/dL"),
            "tw_public",
            None,
            "2026-03-02",
        ),
    )
    .await?;

    let plain = w
        .connect_real(&w.tok_scopes(without(&["read:sensitive"])).await?)
        .await?;
    let search = plain
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Synthetic panel", "detail": "full"}),
        )
        .await?
        .ok();
    assert_eq!(
        col(&search["data"]["results"], "src"),
        vec![json!(public_src)],
        "reader without read:sensitive must still see the visible printed-name match: {search}"
    );
    assert_eq!(search["withheld"]["sensitive"], 1, "{search}");

    let trend = plain
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Synthetic panel", "window": "all"}),
        )
        .await?
        .ok();
    assert_eq!(arr(&trend["data"]["points"]).len(), 1, "{trend}");
    assert_eq!(trend["withheld"]["sensitive"], 1, "{trend}");

    // A reader who CAN see sensitive rows still gets exact slug selection.
    let full = w.connect_real(&as_reported(&w).await?).await?;
    let full_search = full
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Synthetic panel", "detail": "full"}),
        )
        .await?
        .ok();
    assert_eq!(arr(&full_search["data"]["results"]).len(), 1, "{full_search}");
    assert_eq!(
        full_search["data"]["results"][0]["group"],
        json!("synthetic_panel"),
        "{full_search}"
    );
    Ok(())
}

#[tokio::test]
async fn observation_choice_colliding_with_wearable_metric_resolves_observation_series() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', 'Synthetic Watch') \
         returning id",
    )
    .bind(pid)
    .fetch_one(&w.db.pool)
    .await?;
    sqlx::query(
        "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
         v_p10, v_p50, v_p90, coverage) values ($1, 'hr_resting', $2, 'day', '2026-03-03T00:00:00Z', 1, 55, 55, 55, \
         55, 55, 55, 55, 1)",
    )
    .bind(pid)
    .bind(sid)
    .execute(&w.db.pool)
    .await?;

    add(
        &w,
        obs(
            "Synthetic HR resting",
            "62",
            Some("/min"),
            "hr_resting@lab_a",
            None,
            "2026-03-01",
        )
        .category("vital-signs"),
    )
    .await?;
    add(
        &w,
        obs(
            "Synthetic HR resting",
            "64",
            Some("/min"),
            "hr_resting@lab_b",
            None,
            "2026-03-05",
        )
        .category("vital-signs"),
    )
    .await?;
    add(
        &w,
        obs(
            "Synthetic HR active",
            "110",
            Some("/min"),
            "hr_active@lab_a",
            None,
            "2026-03-02",
        )
        .category("vital-signs"),
    )
    .await?;

    let readers = [
        (
            "no_wearables_lab_visible",
            Tok {
                scopes: scopes(&["read:vitals", "read:labs"]),
                units: "as_reported",
                ..Tok::default()
            },
            false,
        ),
        (
            "with_wearables_lab_visible",
            Tok {
                units: "as_reported",
                ..Tok::default()
            },
            false,
        ),
        (
            "vitals_only_hidden_labs",
            Tok {
                scopes: scopes(&["read:vitals"]),
                units: "as_reported",
                ..Tok::default()
            },
            true,
        ),
    ];

    for (label, tok, hide_labs) in readers {
        let c = w.connect_real(&w.token(tok).await?).await?;
        let amb = c
            .call(
                "get_trend",
                json!({"profile": "alex", "code": "Synthetic HR", "window": "all"}),
            )
            .await?
            .ok();
        let choices = arr(&amb["data"]["choices"]);
        assert_eq!(choices.len(), 2, "{label}: expected 2 choices, got {amb}");
        let resting_code = choices
            .iter()
            .filter_map(|ch| ch["code"].as_str())
            .find(|code| code.contains("hr_resting"))
            .expect("hr_resting choice")
            .to_string();
        if hide_labs {
            let text = amb.to_string().to_lowercase();
            assert!(!text.contains("lab_a") && !text.contains("lab_b"), "{label}: {amb}");
        }

        let trend = c
            .call(
                "get_trend",
                json!({"profile": "alex", "code": resting_code, "window": "all"}),
            )
            .await?
            .ok();
        assert!(trend["data"].get("choices").is_none(), "{label}: {trend}");
        let pts = arr(&trend["data"]["points"]);
        assert_eq!(
            pts.len(),
            2,
            "{label}: choice {resting_code} must resolve the 2 observation points, not wearable rollup: {trend}"
        );
        let values: Vec<f64> = pts.iter().filter_map(|p| p["value"].as_f64()).collect();
        assert_eq!(values, vec![62.0, 64.0], "{label}: {trend}");
        if hide_labs {
            let text = trend.to_string().to_lowercase();
            assert!(!text.contains("lab_a") && !text.contains("lab_b"), "{label}: {trend}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_empty_search_says_measured_but_filtered_or_withheld_apart_from_not_measured() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    // September 2026 holds a normal LDL (97): flagged_only leaves it out, it was measured
    let filtered = c
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "13457-7", "flagged_only": true,
                   "from": "2026-09-01", "to": "2026-09-30"}),
        )
        .await?
        .ok();
    assert_eq!(filtered["data"]["results"], json!([]), "{filtered}");
    assert!(filtered["data"].get("not_measured").is_none(), "{filtered}");
    assert!(
        says(&filtered, "1 matching results in this window carry no flag"),
        "{filtered}"
    );

    // a window with nothing at all is not measured
    let empty = c
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "13457-7", "from": "2010-01-01", "to": "2010-12-31"}),
        )
        .await?
        .ok();
    assert_eq!(empty["data"]["not_measured"], true, "{empty}");

    // only a sensitive row matches, and the token may not read sensitive rows
    add(
        &w,
        obs("Synthetic secret", "7", Some("mg/dL"), "tw_secret", None, "2026-03-01").sensitive("sexual_health"),
    )
    .await?;
    backdate(&w).await?;
    let plain = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    let held = plain
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Synthetic secret"}),
        )
        .await?
        .ok();
    assert_eq!(held["data"]["results"], json!([]), "{held}");
    assert!(held["data"].get("not_measured").is_none(), "{held}");
    assert_eq!(held["withheld"]["sensitive"], 1, "{held}");
    let trend = plain
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Synthetic secret", "window": "all", "as_of": "2026-04-01"}),
        )
        .await?
        .ok();
    assert!(trend["data"].get("not_measured").is_none(), "{trend}");
    assert!(says(&trend, "Matching results in this window are withheld"), "{trend}");

    // the token may read vitals but not labs: the LDL rows are withheld by scope, not absent
    let vitals = w.connect(&w.tok_scopes(scopes(&["read:vitals"])).await?).await?;
    let by_scope = vitals
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "13457-7", "category": "lab"}),
        )
        .await?;
    let env = by_scope.ok();
    assert_eq!(env["data"]["results"], json!([]), "{env}");
    assert!(arr(&env["withheld"]["by_scope"]).contains(&json!("labs")), "{env}");
    assert!(env["data"].get("not_measured").is_none(), "{env}");
    Ok(())
}

#[tokio::test]
async fn flagged_only_leaves_out_wearable_days_and_says_so() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', 'Synthetic Watch') \
         returning id",
    )
    .bind(pid)
    .fetch_one(&w.db.pool)
    .await?;
    sqlx::query(
        "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
         v_p10, v_p50, v_p90, coverage) values ($1, 'hr_resting', $2, 'day', '2026-11-03T00:00:00Z', 1, 55, 55, 55, \
         55, 55, 55, 55, 1)",
    )
    .bind(pid)
    .bind(sid)
    .execute(&w.db.pool)
    .await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let env = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "hr_resting", "category": "wearable", "flagged_only": true,
                   "as_of": "2026-11-05"}),
        )
        .await?
        .ok();
    assert_eq!(env["data"]["results"], json!([]), "{env}");
    assert!(env["data"].get("not_measured").is_none(), "{env}");
    assert!(says(&env, "Wearable days carry no flag"), "{env}");
    Ok(())
}

#[tokio::test]
async fn resolution_shows_only_codes_of_rows_the_answer_reads() -> R {
    let w = world().await?;
    let shown = add(
        &w,
        obs(
            "Synthetic delta",
            "5",
            Some("mg/dL"),
            "tw_delta",
            Some("90001-1"),
            "2025-06-01",
        ),
    )
    .await?;
    // a second code on a retracted row
    let gone = add(
        &w,
        obs(
            "Synthetic delta",
            "6",
            Some("mg/dL"),
            "tw_delta",
            Some("90002-2"),
            "2025-07-01",
        ),
    )
    .await?;
    {
        let mut c = w.conn().await?;
        retract_observation(&mut c, src_obs_id(&w, &gone).await?, "entered in error").await?;
    }
    // a third on a sensitive row, and a fourth measured after the as_of the call asks for
    add(
        &w,
        obs(
            "Synthetic delta",
            "7",
            Some("mg/dL"),
            "tw_delta",
            Some("90003-3"),
            "2025-08-01",
        )
        .sensitive("sexual_health"),
    )
    .await?;
    backdate(&w).await?;
    let plain = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    let delta = json!({"profile": "alex", "query": "Synthetic delta", "detail": "full"});
    let later = add_later(&w).await?;
    let search = plain.call("search_observations", delta.clone()).await?.ok();
    let mut srcs = col(&search["data"]["results"], "src");
    srcs.sort_by_key(ToString::to_string);
    let mut want = vec![json!(shown), json!(later)];
    want.sort_by_key(ToString::to_string);
    assert_eq!(srcs, want, "{search}");
    // not the retracted row's code, nor the sensitive row's
    assert_eq!(
        search["data"]["resolved"]["codes"],
        json!(["LOINC:90001-1", "LOINC:90004-4"]),
        "{search}"
    );
    assert_eq!(search["withheld"]["sensitive"], 1, "{search}");
    let trend = plain
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Synthetic delta", "window": "all"}),
        )
        .await?
        .ok();
    assert_eq!(
        trend["data"]["codes"],
        json!(["LOINC:90001-1", "LOINC:90004-4"]),
        "{trend}"
    );
    // pinned before the fourth row was measured: its code is not part of the answer either
    let mut pinned = delta.clone();
    pinned["as_of"] = json!("2026-01-05");
    let before = plain.call("search_observations", pinned).await?.ok();
    let codes = before["data"]["resolved"]["codes"].clone();
    assert!(arr(&codes).contains(&json!("LOINC:90001-1")), "{before}");
    assert!(!arr(&codes).contains(&json!("LOINC:90004-4")), "{before}");
    assert!(!arr(&codes).contains(&json!("LOINC:90003-3")), "{before}");
    // a search by the retracted row's code finds nothing, and names nothing
    let by_gone = plain
        .call("search_observations", json!({"profile": "alex", "loinc": "90002-2"}))
        .await?
        .ok();
    assert_eq!(by_gone["data"]["results"], json!([]), "{by_gone}");
    assert_eq!(by_gone["data"]["resolved"]["codes"], json!([]), "{by_gone}");
    assert_eq!(by_gone["data"]["resolved"]["alias_groups"], json!([]), "{by_gone}");
    Ok(())
}

#[tokio::test]
async fn buckets_count_and_cite_only_the_values_they_average() -> R {
    let w = world().await?;
    let jan = add(
        &w,
        obs("Synthetic eps", "10", Some("mg/dL"), "tw_eps", None, "2026-01-05"),
    )
    .await?;
    let jan_text = add(
        &w,
        obs("Synthetic eps", "positive", Some("mg/dL"), "tw_eps", None, "2026-01-10").text("positive"),
    )
    .await?;
    let feb_text = add(
        &w,
        obs("Synthetic eps", "negative", Some("mg/dL"), "tw_eps", None, "2026-02-10").text("negative"),
    )
    .await?;
    add(
        &w,
        obs("Synthetic eps", "12", Some("mg/dL"), "tw_eps", None, "2026-03-05"),
    )
    .await?;
    add(
        &w,
        obs("Synthetic eps", "14", Some("mg/dL"), "tw_eps", None, "2026-03-20"),
    )
    .await?;
    // the newest result is in a unit the series cannot use
    let apr = add(
        &w,
        obs("Synthetic eps", "5", Some("mmol/L"), "tw_eps", None, "2026-04-02"),
    )
    .await?;
    backdate(&w).await?;
    let c = w.connect(&as_reported(&w).await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Synthetic eps", "window": "all", "resolution": "month",
                   "as_of": "2026-05-01"}),
        )
        .await?
        .ok();
    let points = arr(&env["data"]["points"]);
    let bucket = |date: &str| {
        points
            .iter()
            .find(|p| p["date"] == date && p.get("n").is_some())
            .cloned()
    };
    // January averages its one number: n 1, cited by that row alone
    let january = bucket("2026-01-01").expect("a January bucket");
    assert_eq!(january["n"], 1, "{env}");
    assert_eq!(january["src"], json!(jan), "{env}");
    assert_eq!(bucket("2026-03-01").expect("a March bucket")["n"], 2, "{env}");
    // the text results and the other unit are kept, apart, as printed
    let apart: Vec<Value> = col(&env["data"]["points"], "src")
        .into_iter()
        .filter(|s| [json!(jan_text), json!(feb_text), json!(apr)].contains(s))
        .collect();
    assert_eq!(apart.len(), 3, "{env}");
    assert!(
        says(&env, "Text results and values in a unit the series cannot use"),
        "{env}"
    );
    assert_eq!(env["data"]["stats"]["n"], 2, "{env}");
    // the newest result cannot count, so there is no latest change to describe
    assert_eq!(env["data"]["stats"]["last_vs_previous_pct"], Value::Null, "{env}");
    // and a numeric value without a canonical one is said, not dropped in silence
    assert!(
        says(&env, "Some points are in a unit that could not be converted"),
        "{env}"
    );
    Ok(())
}

#[tokio::test]
async fn accented_query_matches_unmapped_analyte_folded_slug() -> R {
    let w = world().await?;
    // Stored with unaccented printed name under folded slug; an accented query misses both
    // `slug_of` (strips non-ASCII) and raw printed-name substring, and only matches via folded slug.
    let shown = add(
        &w,
        obs(
            "Acido sintetico unico",
            "42",
            Some("mg/dL"),
            "acido_sintetico_unico",
            None,
            "2026-03-01",
        ),
    )
    .await?;
    add(
        &w,
        obs(
            "Acido sintetico oculto",
            "99",
            Some("mg/dL"),
            "acido_sintetico_oculto",
            None,
            "2026-03-02",
        )
        .sensitive("sexual_health"),
    )
    .await?;
    let plain = w
        .connect_real(&w.tok_scopes(without(&["read:sensitive"])).await?)
        .await?;
    let env = plain
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Ácido sintético único"}),
        )
        .await?
        .ok();
    assert_eq!(col(&env["data"]["results"], "src"), vec![json!(shown)], "{env}");
    assert_eq!(env["data"]["resolved"]["method"], json!("name_match"), "{env}");
    let held = plain
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Ácido sintético oculto"}),
        )
        .await?
        .ok();
    assert_eq!(held["data"]["results"], json!([]), "{held}");
    assert!(held["data"].get("not_measured").is_none(), "{held}");
    assert_eq!(held["withheld"]["sensitive"], 1, "{held}");
    Ok(())
}

#[tokio::test]
async fn ambiguous_trend_paginates_oversized_choices() -> R {
    let w = world().await?;
    for i in 1..=150 {
        let name = format!("Synthetic bigpanel item {i:03}");
        let group = format!("tw_bigpanel_analyte_choice_{i:03}");
        let loinc = format!("91{i:03}-1");
        add(&w, obs(&name, "10", Some("mg/dL"), &group, Some(&loinc), "2026-03-01")).await?;
    }
    backdate(&w).await?;
    let c = w.connect_real(&as_reported(&w).await?).await?;
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut pages = 0usize;
    let mut cursor: Option<String> = None;
    loop {
        let mut args = json!({
            "profile": "alex",
            "code": "Synthetic bigpanel",
            "window": "all",
            "as_of": "2026-04-01",
        });
        if let Some(cur) = &cursor {
            args["cursor"] = json!(cur);
        }
        let env = c.call("get_trend", args).await?.ok();
        assert_eq!(env["data"]["points"], json!([]), "{env}");
        let choices = arr(&env["data"]["choices"]);
        assert!(!choices.is_empty(), "{env}");
        for ch in choices {
            let code = ch["code"].as_str().expect("choice code").to_string();
            assert!(seen.insert(code), "duplicate choice across pages: {env}");
        }
        pages += 1;
        cursor = env["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
        assert!(pages < 20, "too many pages");
    }
    assert!(pages > 1, "expected choices to paginate across multiple pages");
    assert_eq!(seen.len(), 150);
    Ok(())
}

#[tokio::test]
async fn flagged_only_reports_excluded_rows_even_when_other_matches_are_withheld() -> R {
    let w = world().await?;
    add(
        &w,
        obs("Synthetic combo", "10", Some("mg/dL"), "tw_combo", None, "2026-03-01").flag("N"),
    )
    .await?;
    add(
        &w,
        obs("Synthetic combo", "99", Some("mg/dL"), "tw_combo", None, "2026-03-02")
            .flag("H")
            .sensitive("sexual_health"),
    )
    .await?;
    let plain = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    let env = plain
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Synthetic combo", "flagged_only": true}),
        )
        .await?
        .ok();
    assert_eq!(env["data"]["results"], json!([]), "{env}");
    assert!(env["data"].get("not_measured").is_none(), "{env}");
    assert_eq!(env["withheld"]["sensitive"], 1, "{env}");
    assert!(says(&env, "Matching results in this window are withheld"), "{env}");
    assert!(says(&env, "1 matching results in this window carry no flag"), "{env}");
    Ok(())
}

#[tokio::test]
async fn flagged_only_counts_all_matching_wearable_days_in_summary_mode() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', 'Synthetic Watch') \
         returning id",
    )
    .bind(pid)
    .fetch_one(&w.db.pool)
    .await?;
    for day in ["2026-11-01", "2026-11-02", "2026-11-03"] {
        sqlx::query(
            "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
             v_p10, v_p50, v_p90, coverage) values ($1, 'hr_resting', $2, 'day', $3::timestamptz, 1, 55, 55, 55, \
             55, 55, 55, 55, 1)",
        )
        .bind(pid)
        .bind(sid)
        .bind(format!("{day}T00:00:00Z"))
        .execute(&w.db.pool)
        .await?;
    }
    let c = w.connect_real(&w.tok().await?).await?;
    let flagged = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "hr_resting", "category": "wearable", "flagged_only": true,
                   "as_of": "2026-11-05"}),
        )
        .await?
        .ok();
    assert_eq!(flagged["data"]["results"], json!([]), "{flagged}");
    assert!(flagged["data"].get("not_measured").is_none(), "{flagged}");
    assert!(says(&flagged, "Wearable days carry no flag"), "{flagged}");
    assert!(
        says(&flagged, "3 matching results in this window carry no flag"),
        "{flagged}"
    );
    // ordinary summary mode still renders only the latest day
    let summary = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "hr_resting", "category": "wearable", "as_of": "2026-11-05"}),
        )
        .await?
        .ok();
    assert_eq!(arr(&summary["data"]["results"]).len(), 1, "{summary}");
    assert_eq!(summary["data"]["results"][0]["date"], json!("2026-11-03"), "{summary}");
    Ok(())
}

#[tokio::test]
async fn latest_result_uses_clinical_day_order_not_utc_instant_order() -> R {
    let w = world().await?;
    add(
        &w,
        obs("Synthetic tz", "10", Some("mg/dL"), "tw_tz", None, "2026-03-01"),
    )
    .await?;
    let num_src = add(
        &w,
        obs("Synthetic tz", "20", Some("mg/dL"), "tw_tz", None, "2026-04-01"),
    )
    .await?;
    let text_src = add(
        &w,
        obs("Synthetic tz", "positive", Some("mg/dL"), "tw_tz", None, "2026-04-02").text("positive"),
    )
    .await?;
    // Give the 2026-04-02 clinical-day text row an earlier UTC instant than the 2026-04-01 numeric
    // row (e.g. UTC+2 vs UTC-5), so effective_at order puts the numeric row last while local_date
    // order puts the non-contributing text row last.
    sqlx::query("alter table observation disable trigger user")
        .execute(&w.db.pool)
        .await?;
    sqlx::query(
        "update observation set effective_at = '2026-04-01T23:45:00Z', effective_date = '2026-04-01', \
         effective_precision = 'exact', effective_offset_minutes = -300 where src_id = $1",
    )
    .bind(&num_src)
    .execute(&w.db.pool)
    .await?;
    sqlx::query(
        "update observation set effective_at = '2026-04-01T23:30:00Z', effective_date = '2026-04-02', \
         effective_precision = 'exact', effective_offset_minutes = 120 where src_id = $1",
    )
    .bind(&text_src)
    .execute(&w.db.pool)
    .await?;
    sqlx::query("alter table observation enable trigger user")
        .execute(&w.db.pool)
        .await?;
    backdate(&w).await?;
    let c = w.connect(&as_reported(&w).await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Synthetic tz", "window": "all", "resolution": "raw",
                   "as_of": "2026-05-01"}),
        )
        .await?
        .ok();
    assert_eq!(env["data"]["stats"]["n"], 2, "{env}");
    assert_eq!(env["data"]["stats"]["last_vs_previous_pct"], Value::Null, "{env}");
    Ok(())
}

#[tokio::test]
async fn mapped_lab_group_without_visible_rows_does_not_fall_back_to_substring() -> R {
    let w = world().await?;
    // A mapped vocabulary group ("iron") exists only as a withheld sensitive row, while a visible
    // unmapped row has "iron" in its printed name. The substring-only row is a different analyte
    // and must NOT be returned as the answer; the withheld "iron" row is still counted.
    add(
        &w,
        obs("Iron", "80", Some("ug/dL"), "iron", Some("2498-4"), "2026-03-01").sensitive("sexual_health"),
    )
    .await?;
    add(
        &w,
        obs(
            "Iron synthetic panel",
            "310",
            Some("ug/dL"),
            "tw_iron_panel",
            Some("90055-5"),
            "2026-03-02",
        ),
    )
    .await?;
    let plain = w
        .connect_real(&w.tok_scopes(without(&["read:sensitive"])).await?)
        .await?;
    let env = plain
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "iron", "category": "lab"}),
        )
        .await?
        .ok();
    assert_eq!(env["data"]["results"], json!([]), "{env}");
    assert!(env["data"].get("not_measured").is_none(), "{env}");
    assert_eq!(env["withheld"]["sensitive"], 1, "{env}");
    assert_eq!(env["data"]["resolved"]["method"], json!("normalizer"), "{env}");
    assert_eq!(env["data"]["resolved"]["codes"], json!([]), "{env}");
    assert_eq!(env["data"]["resolved"]["alias_groups"], json!(["iron"]), "{env}");
    Ok(())
}

#[tokio::test]
async fn mapped_query_does_not_return_substring_only_analyte_as_answer() -> R {
    let w = world().await?;
    // Only TIBC rows exist ("Iron binding capacity"); serum Iron was never measured.
    add(
        &w,
        obs(
            "Iron binding capacity",
            "310",
            Some("ug/dL"),
            "tw_tibc",
            Some("2500-7"),
            "2026-03-01",
        ),
    )
    .await?;
    add(
        &w,
        obs(
            "Iron binding capacity",
            "329",
            Some("ug/dL"),
            "tw_tibc",
            Some("2500-7"),
            "2026-03-15",
        ),
    )
    .await?;
    let c = w.connect_real(&as_reported(&w).await?).await?;

    let search = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "iron", "category": "lab"}),
        )
        .await?
        .ok();
    assert_eq!(search["data"]["results"], json!([]), "{search}");
    assert_eq!(search["data"]["not_measured"], json!(true), "{search}");
    assert_eq!(search["data"]["resolved"]["method"], json!("normalizer"), "{search}");
    assert_eq!(search["data"]["resolved"]["alias_groups"], json!(["iron"]), "{search}");
    assert_eq!(search["data"]["resolved"]["codes"], json!([]), "{search}");

    let trend = c
        .call("get_trend", json!({"profile": "alex", "code": "iron", "window": "all"}))
        .await?
        .ok();
    assert_eq!(trend["data"]["points"], json!([]), "{trend}");
    assert_eq!(trend["data"]["not_measured"], json!(true), "{trend}");
    assert_eq!(trend["data"]["name"], json!("iron"), "{trend}");
    assert_eq!(trend["data"]["codes"], json!([]), "{trend}");
    assert_eq!(trend["data"]["stats"]["n"], json!(0), "{trend}");
    assert!(trend["data"]["stats"].get("last_vs_previous_pct").is_none(), "{trend}");
    Ok(())
}

#[tokio::test]
async fn mapped_lab_group_without_visible_rows_falls_back_to_exact_or_folded_slug() -> R {
    let w = world().await?;
    // Pre-mapping rows stored under the analyte slug with a lab suffix (never mapped to the
    // canonical group) are still found by exact/folded-slug fallback, while substring-only
    // analytes are excluded.
    let pre_iron = add(&w, obs("Iron", "85", Some("ug/dL"), "iron@lab_a", None, "2026-03-01")).await?;
    add(
        &w,
        obs(
            "Iron binding capacity",
            "310",
            Some("ug/dL"),
            "tw_tibc",
            Some("2500-7"),
            "2026-03-02",
        ),
    )
    .await?;
    let pre_uric = add(
        &w,
        obs(
            "Acido urico",
            "5.4",
            Some("mg/dL"),
            "acido_urico@lab_a",
            None,
            "2026-03-03",
        ),
    )
    .await?;
    add(
        &w,
        obs(
            "Acido urico sintético panel",
            "400",
            Some("mg/dL"),
            "tw_uric_panel",
            None,
            "2026-03-04",
        ),
    )
    .await?;

    let c = w.connect_real(&as_reported(&w).await?).await?;

    let iron_search = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "iron", "category": "lab"}),
        )
        .await?
        .ok();
    assert_eq!(
        col(&iron_search["data"]["results"], "src"),
        vec![json!(pre_iron)],
        "{iron_search}"
    );
    assert_eq!(
        iron_search["data"]["resolved"]["method"],
        json!("name_match"),
        "{iron_search}"
    );

    let iron_trend = c
        .call("get_trend", json!({"profile": "alex", "code": "iron", "window": "all"}))
        .await?
        .ok();
    assert_eq!(arr(&iron_trend["data"]["points"]).len(), 1, "{iron_trend}");
    assert_eq!(iron_trend["data"]["points"][0]["src"], json!(pre_iron), "{iron_trend}");

    let uric_search = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Ácido úrico", "category": "lab"}),
        )
        .await?
        .ok();
    assert_eq!(
        col(&uric_search["data"]["results"], "src"),
        vec![json!(pre_uric)],
        "{uric_search}"
    );
    assert_eq!(
        uric_search["data"]["resolved"]["method"],
        json!("name_match"),
        "{uric_search}"
    );
    Ok(())
}

#[tokio::test]
async fn wearable_withholding_respects_search_window_and_as_of() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', 'Synthetic Watch') \
         returning id",
    )
    .bind(pid)
    .fetch_one(&w.db.pool)
    .await?;
    sqlx::query(
        "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
         v_p10, v_p50, v_p90, coverage) values ($1, 'hr_resting', $2, 'day', '2026-11-03T00:00:00Z', 1, 55, 55, 55, \
         55, 55, 55, 55, 1)",
    )
    .bind(pid)
    .bind(sid)
    .execute(&w.db.pool)
    .await?;
    let labs_only = w.connect_real(&w.tok_scopes(scopes(&["read:labs"])).await?).await?;
    // Outside [from, to]: no wearable day in window, so must not report wearables as withheld
    let out_of_window = labs_only
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "hr_resting", "from": "2025-01-01", "to": "2025-12-31"}),
        )
        .await?
        .ok();
    assert_eq!(out_of_window["data"]["results"], json!([]), "{out_of_window}");
    assert!(
        !arr(&out_of_window["withheld"]["by_scope"]).contains(&json!("wearables")),
        "{out_of_window}"
    );
    assert_eq!(out_of_window["data"]["not_measured"], json!(true), "{out_of_window}");

    // Before as_of: rollup is after the pin, so must not leak existence via withheld.by_scope
    let before_as_of = labs_only
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "hr_resting", "as_of": "2026-10-01"}),
        )
        .await?
        .ok();
    assert_eq!(before_as_of["data"]["results"], json!([]), "{before_as_of}");
    assert!(
        !arr(&before_as_of["withheld"]["by_scope"]).contains(&json!("wearables")),
        "{before_as_of}"
    );
    assert_eq!(before_as_of["data"]["not_measured"], json!(true), "{before_as_of}");

    // In window: matching day exists, so withheld.by_scope reports wearables and omits not_measured
    let in_window = labs_only
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "hr_resting", "from": "2026-11-01", "to": "2026-11-05",
                   "as_of": "2026-11-05"}),
        )
        .await?
        .ok();
    assert_eq!(in_window["data"]["results"], json!([]), "{in_window}");
    assert!(
        arr(&in_window["withheld"]["by_scope"]).contains(&json!("wearables")),
        "{in_window}"
    );
    assert!(in_window["data"].get("not_measured").is_none(), "{in_window}");
    assert!(
        says(&in_window, "Matching results in this window are withheld"),
        "{in_window}"
    );
    Ok(())
}
