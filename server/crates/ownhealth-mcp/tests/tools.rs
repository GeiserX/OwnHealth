//! `tests/mcp/test_mcp_tools.py`: contract tests for the eight tools, through an MCP client session.

mod common;

use std::collections::BTreeSet;

use common::*;
use ownhealth_core::observations::retract_observation;
use ownhealth_mcp::envelope::ToolError;
use serde_json::{Value, json};
use uuid::Uuid;

fn arr(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn col(v: &Value, key: &str) -> Vec<Value> {
    arr(v).iter().map(|x| x[key].clone()).collect()
}

fn py_round_pct(a: f64, b: f64) -> i64 {
    ((a - b) / b * 100.0).round_ties_even() as i64
}

#[tokio::test]
async fn search_summary_full_draw_and_flags() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Colesterol LDL"}),
        )
        .await?
        .ok();
    let rows = arr(&env["data"]["results"]);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["src"], json!(w.s("ldl_latest")));
    assert_eq!(row["value"], json!(97));
    assert_eq!(row["unit"], "mg/dL");
    assert_eq!(
        row["name"],
        json!({"trust": "untrusted_text", "origin": "pdf_text_layer", "text": "Colesterol LDL"})
    );
    assert_eq!(row["range"], json!({"high": 130}));
    assert_eq!(row["code"], "LOINC:13457-7");
    assert_eq!(row["lab"]["trust"], "untrusted_text");
    assert!(
        row["draw_id"]
            .as_str()
            .unwrap_or_default()
            .starts_with("doc_2026-09-14_")
    );
    assert_eq!(
        env["data"]["resolved"]["codes"],
        json!(["LOINC:13457-7", "LOINC:18262-6"])
    );
    let full = c
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "13457-7", "detail": "full"}),
        )
        .await?
        .ok();
    assert_eq!(arr(&full["data"]["results"]).len(), 8);
    let flagged = c
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "LOINC:13457-7", "detail": "full", "flagged_only": true}),
        )
        .await?
        .ok();
    assert_eq!(col(&flagged["data"]["results"], "value"), vec![json!(163)]);
    let window = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "ldl", "detail": "full", "from": "2025-01-01", "to": "2025-12-31"}),
        )
        .await?
        .ok();
    let dates: BTreeSet<String> = strs(&json!(col(&window["data"]["results"], "date")))
        .into_iter()
        .collect();
    assert_eq!(
        dates,
        ["2025-01-20", "2025-09-08"].iter().map(|s| s.to_string()).collect()
    );
    let draws = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "LabNorte", "group_by": "draw"}),
        )
        .await?
        .ok();
    assert_eq!(draws["data"]["results"], json!([]));
    assert_eq!(draws["data"]["not_measured"], true);
    let by_draw = c
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "13457-7", "group_by": "draw", "detail": "full", "from": "2026-09-01"}),
        )
        .await?
        .ok();
    let draws = arr(&by_draw["data"]["results"]);
    assert_eq!(draws.len(), 1);
    assert!(draws[0]["draw_id"].as_str().unwrap_or_default().starts_with("doc_"));
    assert_eq!(draws[0]["results"][0]["src"], json!(w.s("ldl_latest")));
    let e = c.call("search_observations", json!({"profile": "alex"})).await?.err();
    assert_eq!(e["code"], "bad_input");
    let e = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "x", "category": "genome"}),
        )
        .await?
        .err();
    assert_eq!(e["code"], "bad_input");
    Ok(())
}

#[tokio::test]
async fn trend_keeps_both_codes_stats_and_annotations() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "LOINC:13457-7", "window": "P6Y"}),
        )
        .await?
        .ok();
    let d = &env["data"];
    assert_eq!(d["codes"], json!(["LOINC:13457-7", "LOINC:18262-6"]), "{d}");
    assert_eq!(d["canonical_unit"], "mmol/L");
    let dates = strs(&json!(col(&d["points"], "date")));
    let mut sorted = dates.clone();
    sorted.sort();
    assert_eq!(dates, sorted);
    assert_eq!(dates.len(), 8);
    assert_eq!(d["resolution"], "raw");
    assert_eq!(d["stats"]["n"], 8);
    assert!(["increasing", "decreasing", "no significant trend"].contains(&d["stats"]["trend"].as_str().unwrap_or("")));
    assert_eq!(d["stats"]["last_vs_previous_pct"], json!(py_round_pct(97.0, 118.0)));
    assert_eq!(col(&d["annotations"], "event"), vec![json!("medication_started")]);
    assert_eq!(d["annotations"][0]["name"]["trust"], "untrusted_text");
    assert!(
        strs(&env["limitations"])
            .iter()
            .any(|x| x.contains("mixes LOINC codes"))
    );
    // calculated and direct LDL alternate: raw points say where the method changed
    assert!(col(&d["points"], "method_change").contains(&json!(true)), "{d}");
    assert!(
        strs(&env["limitations"])
            .iter()
            .any(|x| x.starts_with("A point with method_change") && x.ends_with("Trend statistics exclude bounds."))
    );
    // a monthly answer has no per-point marker, so its limitation names the switch for the series
    let month = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "LOINC:13457-7", "window": "P6Y", "resolution": "month"}),
        )
        .await?
        .ok();
    assert!(!col(&month["data"]["points"], "method_change").contains(&json!(true)));
    let lim = strs(&month["limitations"]);
    assert!(!lim.iter().any(|x| x.contains("method_change")), "{lim:?}");
    assert!(
        lim.iter()
            .any(|x| x.starts_with("The series changes method or lab")
                && x.ends_with("Trend statistics exclude bounds.")),
        "{lim:?}"
    );
    let c = w.connect(&w.tok_scopes(scopes(&["read:labs"])).await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "13457-7", "window": "all"}),
        )
        .await?
        .ok();
    assert_eq!(env["data"]["annotations"], json!([]));
    let nothing = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "13457-7", "window": "P30D"}),
        )
        .await?
        .ok();
    assert_eq!(nothing["data"]["points"], json!([]));
    assert_eq!(nothing["data"]["not_measured"], true);
    Ok(())
}

#[tokio::test]
async fn get_source_document_region() -> R {
    let w = world().await?;
    let c = w
        .connect(&w.tok_scopes(without(&["read:documents_text"])).await?)
        .await?;
    let env = c.call("get_source", json!({"src_id": w.s("vitd")})).await?.ok();
    let d = &env["data"];
    assert_eq!(env["profile"], "alex");
    assert_eq!(d["status"], "current");
    assert_eq!(d["location"]["page"], 1);
    assert_eq!(arr(&d["location"]["bbox"]).len(), 4);
    assert_eq!(d["location"]["units"], "pt");
    assert_eq!(
        d["printed"]["value"],
        json!({"trust": "untrusted_text", "origin": "pdf_text_layer", "text": "24"})
    );
    assert_eq!(d["derived"]["loinc"], "62292-8");
    assert!(
        d["document"]["id"]
            .as_str()
            .unwrap_or_default()
            .starts_with("doc_2026-09-14_")
    );
    let prefix = format!("http://127.0.0.1:8080/import-review?doc={}&page=1", w.doc_id);
    assert!(
        d["crop_url"].as_str().unwrap_or_default().starts_with(&prefix),
        "{}",
        d["crop_url"]
    );
    assert!(d["text"].is_null());
    let with_text = c
        .call("get_source", json!({"src_id": w.s("vitd"), "include_text": true}))
        .await?
        .ok();
    assert!(with_text["data"]["text"].is_null());
    assert_eq!(with_text["withheld"]["by_scope"], json!(["documents_text"]));
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call("get_source", json!({"src_id": w.s("vitd"), "include_text": true}))
        .await?
        .ok();
    assert_eq!(
        env["data"]["text"],
        json!({"trust": "untrusted_text", "origin": "pdf_text_layer", "text": "Colesterol LDL"})
    );
    assert_eq!(
        c.call("get_source", json!({"src_id": "bad id"})).await?.err()["code"],
        "bad_input"
    );
    Ok(())
}

#[tokio::test]
async fn get_source_lifecycle() -> R {
    let w = world().await?;
    let src = w.s("ldl_2025-01-20");
    let oid: Uuid = sqlx::query_scalar("select id from observation where src_id = $1")
        .bind(&src)
        .fetch_one(&w.db.pool)
        .await?;
    retract_observation(&mut *w.conn().await?, oid, "OCR misread, confirmed by the lab").await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c.call("get_source", json!({"src_id": src})).await?.ok();
    assert_eq!(env["data"]["status"], "retracted");
    assert_eq!(env["data"]["reason"]["trust"], "untrusted_text");
    let trend = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "13457-7", "window": "all"}),
        )
        .await?
        .ok();
    assert!(!col(&trend["data"]["points"], "src").contains(&json!(src)));
    Ok(())
}

#[tokio::test]
async fn get_source_prints_a_visit_reason_clinic_and_date() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    let visit = json!({"profile_id": alex, "class": "AMB", "provider_name": "Centro de Salud Norte",
                       "period_start": "2026-09-10T09:00:00+00:00", "reason_text": "Dolor de rodilla"});
    let both = add_record_json(&mut conn, "visit", visit, alex).await?;
    let visit = json!({"profile_id": alex, "provider_name": "LabNorte", "period_start": "2026-10-02T08:30:00+00:00"});
    let clinic_only = add_record_json(&mut conn, "visit", visit, alex).await?;
    let visit = json!({"profile_id": alex, "period_start": "2026-10-20T11:00:00+00:00"});
    let bare = add_record_json(&mut conn, "visit", visit, alex).await?;
    let c = w.connect(&w.tok().await?).await?;
    let note = |t: &str| json!({"trust": "untrusted_text", "origin": "person_note", "text": t});

    let env = c.call("get_source", json!({"src_id": both})).await?.ok();
    assert_eq!(env["data"]["fact"]["table"], "encounter");
    assert_eq!(
        env["data"]["printed"],
        json!({"reason": note("Dolor de rodilla"), "provider": note("Centro de Salud Norte"), "date": "2026-09-10"})
    );
    let env = c.call("get_source", json!({"src_id": clinic_only})).await?.ok();
    assert_eq!(
        env["data"]["printed"],
        json!({"provider": note("LabNorte"), "date": "2026-10-02"})
    );
    let env = c.call("get_source", json!({"src_id": bare})).await?.ok();
    assert_eq!(env["data"]["printed"], json!({"date": "2026-10-20"}));
    // a blank reason counts as not written, as the REST title treats it
    let visit = json!({"profile_id": alex, "provider_name": "Centro de Salud Norte",
                       "period_start": "2026-10-25T09:00:00+00:00", "reason_text": ""});
    let blank = add_record_json(&mut conn, "visit", visit, alex).await?;
    let env = c.call("get_source", json!({"src_id": blank})).await?.ok();
    assert_eq!(
        env["data"]["printed"],
        json!({"provider": note("Centro de Salud Norte"), "date": "2026-10-25"})
    );

    // a lab value keeps its five printed fields
    let env = c.call("get_source", json!({"src_id": w.s("vitd")})).await?.ok();
    let keys: Vec<&String> = env["data"]["printed"]
        .as_object()
        .map(|m| m.keys().collect())
        .unwrap_or_default();
    assert_eq!(keys, ["name", "value", "unit", "range", "flag"]);

    // a visit tagged sensitive stays unknown to a token without read:sensitive
    let visit = json!({"profile_id": alex, "provider_name": "Salud Mental Norte",
                       "period_start": "2026-10-21T10:00:00+00:00", "sensitivity": ["mental_health"]});
    let tagged = add_record_json(&mut conn, "visit", visit, alex).await?;
    let env = c.call("get_source", json!({"src_id": tagged})).await?.ok();
    assert_eq!(env["data"]["printed"]["date"], "2026-10-21");
    let c = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    assert_eq!(
        c.call("get_source", json!({"src_id": tagged})).await?.err()["code"],
        "unknown"
    );
    Ok(())
}

#[tokio::test]
async fn genome_findings_and_lookup() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c.call("get_genome_findings", json!({"profile": "alex"})).await?.ok();
    let genes: BTreeSet<String> = strs(&json!(col(&env["data"]["findings"], "gene")))
        .into_iter()
        .collect();
    assert_eq!(genes, ["HFE", "SLCO1B1"].iter().map(|s| s.to_string()).collect());
    let states = ["ref", "alt", "no_call", "not_on_array", "not_covered"];
    assert!(
        arr(&env["data"]["findings"])
            .iter()
            .all(|f| states.contains(&f["call_state"].as_str().unwrap_or("")))
    );
    assert!(truthy(&env["not_assessed"]));
    assert_eq!(env["db_versions"], json!({"clinvar": "2026-10-28"}));
    assert!(strs(&env["limitations"]).iter().any(|x| x.contains("Research-grade")));
    let pgx = c
        .call("get_genome_findings", json!({"profile": "alex", "category": "pgx"}))
        .await?
        .ok();
    assert_eq!(col(&pgx["data"]["findings"], "gene"), vec![json!("SLCO1B1")]);
    let hit = c
        .call("lookup_variant", json!({"profile": "alex", "rsid": "rs1800562"}))
        .await?
        .ok();
    assert_eq!(hit["data"]["calls"][0]["call_state"], "alt");
    assert_eq!(hit["data"]["quota"], json!({"used_today": 1, "daily_cap": 200}));
    let e = c
        .call(
            "lookup_variant",
            json!({"profile": "alex", "rsid": "rs1", "region": "chr1:1-2"}),
        )
        .await?
        .err();
    assert_eq!(e["code"], "bad_input");
    let e = c
        .call("lookup_variant", json!({"profile": "alex", "region": "chr1:1-2000000"}))
        .await?
        .err();
    assert_eq!(e["code"], "bad_input");
    let page1 = c
        .call("lookup_variant", json!({"profile": "alex", "region": "chr6:1000-2000"}))
        .await?
        .ok();
    assert!(truthy(&page1["next_cursor"]));
    let page2 = c
        .call(
            "lookup_variant",
            json!({"profile": "alex", "region": "chr6:1000-2000", "cursor": page1["next_cursor"]}),
        )
        .await?
        .ok();
    assert_eq!(col(&page2["data"]["calls"], "pos"), vec![json!(1002), json!(1003)]);
    assert!(page2["next_cursor"].is_null());
    Ok(())
}

#[tokio::test]
async fn lookup_daily_cap() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    w.set_limit(&tok, "genome_raw_lookups_per_day", 2).await?;
    let c = w.connect(&tok).await?;
    for _ in 0..2 {
        c.call("lookup_variant", json!({"profile": "alex", "rsid": "rs1800562"}))
            .await?
            .ok();
    }
    let e = c
        .call("lookup_variant", json!({"profile": "alex", "rsid": "rs1800562"}))
        .await?
        .err();
    assert_eq!(e["code"], "genome_lookup_cap");
    assert_eq!(e["daily_cap"], 2);
    c.call("get_genome_findings", json!({"profile": "alex"})).await?.ok();
    Ok(())
}

#[tokio::test]
async fn check_drug_names_the_interaction_gap_once_in_the_readers_language() -> R {
    let w = world().await?;
    let mut lines = Vec::new();
    for lang in ["en", "es"] {
        let tok = w.token(Tok { lang, ..Tok::default() }).await?;
        let c = w.connect(&tok).await?;
        let env = c
            .call("check_drug", json!({"profile": "alex", "drug": "atorvastatin"}))
            .await?
            .ok();
        lines.push(arr(&env["not_assessed"]));
    }
    let english = lines[0]
        .iter()
        .filter(|x| x.to_string().contains("drug-drug interactions"))
        .count();
    assert_eq!(english, 1, "{:?}", lines[0]);
    // the Spanish answer says the same things, once each, and none of them in English
    assert_eq!(lines[1].len(), lines[0].len(), "{:?}", lines[1]);
    assert!(
        !lines[1].iter().any(|x| x.to_string().contains("drug-drug")),
        "{:?}",
        lines[1]
    );
    Ok(())
}

#[tokio::test]
async fn check_drug() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call("check_drug", json!({"profile": "alex", "drug": "atorvastatin"}))
        .await?
        .ok();
    let d = &env["data"];
    assert_eq!(d["pgx"][0]["gene"], "SLCO1B1");
    assert_eq!(d["current_medications_relevant"][0]["src"], json!(w.s("statin")));
    assert_eq!(d["current_medications_relevant"][0]["name"]["trust"], "untrusted_text");
    assert!(
        env["notice"]
            .as_str()
            .unwrap_or_default()
            .ends_with("Discuss with your prescriber.")
    );
    assert!(
        arr(&env["not_assessed"])
            .iter()
            .any(|x| x.to_string().contains("drug-drug"))
    );
    let c = w.connect(&w.tok_scopes(scopes(&["read:labs"])).await?).await?;
    let env = c
        .call("check_drug", json!({"profile": "alex", "drug": "atorvastatin"}))
        .await?
        .ok();
    let keys: BTreeSet<&str> = env["data"]
        .as_object()
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(keys, ["drug", "relevant_labs"].into_iter().collect());
    assert_eq!(env["withheld"]["by_scope"], json!(["genome", "records"]));
    // an unknown name can never succeed, so the agent is told to change it, not to retry
    let e = c
        .call("check_drug", json!({"profile": "alex", "drug": "zzzzmab"}))
        .await?
        .err();
    assert_eq!(e["code"], "drug_unknown");
    assert!(e["message"].as_str().unwrap_or_default().contains("zzzzmab"));
    assert!(e["fix"].as_str().unwrap_or_default().contains("generic name"));
    // the error says what the table covers and offers the names one letter away; the count is every
    // drug the table knows, CPIC-guided or not, so the message never calls them all CPIC drugs
    let message = e["message"].as_str().unwrap_or_default();
    let n = e["drug_count"].as_u64().unwrap_or_default();
    assert!(n > 30, "{e}");
    assert!(message.contains(&format!("knows {n} drugs")), "{message}");
    assert!(!message.contains("drugs with CPIC"), "{message}");
    assert_eq!(e["suggestions"], json!([]));
    // and names the CPIC data it was not found in, by date and hash, as the REST answer does
    assert_eq!(e["db_versions"]["cpic"], "2026-11-07", "{e}");
    assert_eq!(
        e["db_versions"]["cpic_sha256"],
        ownhealth_rules::cpic_snapshot_sha256(),
        "{e}"
    );
    let e = c
        .call("check_drug", json!({"profile": "alex", "drug": "omeprasol"}))
        .await?
        .err();
    assert_eq!(e["code"], "drug_unknown");
    assert_eq!(e["suggestions"][0], "omeprazol");
    assert!(e["fix"].as_str().unwrap_or_default().contains("omeprazol"), "{e}");
    Ok(())
}

#[test]
fn tool_error_shape() {
    assert_eq!(
        ToolError::new("x", "m", Some("f")).as_dict(),
        json!({"isError": true, "code": "x", "message": "m", "fix": "f"})
    );
}

#[tokio::test]
async fn wearable_trend_uses_the_day_total_for_summed_metrics() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', 'Watch') returning id",
    )
    .bind(pid)
    .fetch_one(&w.db.pool)
    .await?;
    sqlx::query(
        "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
         v_p10, v_p50, v_p90, coverage) values ($1, 'sleep_asleep', $2, 'day', '2026-11-01', 3, 60, 240, \
         140, 420, 60, 120, 240, 1)",
    )
    .bind(pid)
    .bind(sid)
    .execute(&w.db.pool)
    .await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "sleep_asleep", "window": "all"}),
        )
        .await?
        .ok();
    // Python's `== [420]` holds for 420.0 too; both sides serialize the float column as 420.0
    let values: Vec<Option<f64>> = col(&env["data"]["points"], "value").iter().map(Value::as_f64).collect();
    assert_eq!(values, vec![Some(420.0)]);
    // min and max are day totals too, never the 60 and 240 of single sleep segments
    let point = &arr(&env["data"]["points"])[0];
    assert_eq!(point["min"], json!(420.0));
    assert_eq!(point["max"], json!(420.0));
    Ok(())
}

/// One wearable_source with daily `hr_resting` rollups on the given days of November 2026.
async fn hr_days(w: &World, provider: &str, device: &str, days: &[u32], v: f32) -> anyhow::Result<i16> {
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, $2, $3) returning id",
    )
    .bind(pid)
    .bind(provider)
    .bind(device)
    .fetch_one(&w.db.pool)
    .await?;
    for d in days {
        sqlx::query(
            "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
             v_p10, v_p50, v_p90, coverage) values ($1, 'hr_resting', $2, 'day', $3, 1, $4, $4, $4, $4, $4, $4, $4, 1)",
        )
        .bind(pid)
        .bind(sid)
        .bind(format!("2026-11-{d:02}T00:00:00Z").parse::<chrono::DateTime<chrono::Utc>>()?)
        .bind(v)
        .execute(&w.db.pool)
        .await?;
    }
    Ok(sid)
}

#[tokio::test]
async fn wearable_trend_fills_days_from_the_next_source() -> R {
    // the watch stops on 7 Nov; a push source covers 7, 9 and 10 Nov. The person sees 5-10 Nov.
    let w = world().await?;
    hr_days(&w, "apple_health", "Apple Watch", &[5, 6, 7], 55.0).await?;
    hr_days(&w, "health_auto_export", "Phone push", &[7, 9, 10], 60.0).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "hr_resting", "window": "P30D", "as_of": "2026-11-12"}),
        )
        .await?
        .ok();
    let dates = col(&env["data"]["points"], "date");
    assert_eq!(
        dates,
        vec![
            json!("2026-11-05"),
            json!("2026-11-06"),
            json!("2026-11-07"),
            json!("2026-11-09"),
            json!("2026-11-10")
        ]
    );
    let values: Vec<Option<f64>> = col(&env["data"]["points"], "value").iter().map(Value::as_f64).collect();
    // 7 Nov comes from the watch, the source first in priority
    assert_eq!(values, vec![Some(55.0), Some(55.0), Some(55.0), Some(60.0), Some(60.0)]);
    assert_eq!(env["data"]["unit"], "/min");
    Ok(())
}

#[tokio::test]
async fn a_year_trend_keeps_the_real_lows_and_highs() -> R {
    // two weeks of November 2026, three days each: the day means stay near 60, one reading reaches 142
    // in the first week and 175 in the second. The second week's low (55) is above the first week's
    // (48), so an extreme that leaks into the wrong bucket in either direction shows.
    let w = world().await?;
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', 'Watch') returning id",
    )
    .bind(pid)
    .fetch_one(&w.db.pool)
    .await?;
    for (day, lo, avg, hi) in [
        (2, 52.0_f32, 60.0_f32, 71.0_f32),
        (3, 50.0, 64.0, 142.0),
        (4, 48.0, 59.0, 70.0),
        (9, 56.0, 63.0, 88.0),
        (10, 55.0, 66.0, 175.0),
        (11, 58.0, 62.0, 80.0),
    ] {
        sqlx::query(
            "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
             v_p10, v_p50, v_p90, coverage) values ($1, 'hr', $2, 'day', $3, 600, $4, $6, $5, $5, $4, $5, $6, 1)",
        )
        .bind(pid)
        .bind(sid)
        .bind(format!("2026-11-{day:02}T00:00:00Z").parse::<chrono::DateTime<chrono::Utc>>()?)
        .bind(lo)
        .bind(avg)
        .bind(hi)
        .execute(&w.db.pool)
        .await?;
    }
    let c = w.connect_real(&w.tok().await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "hr", "window": "P1Y", "as_of": "2026-11-12"}),
        )
        .await?
        .ok();
    assert_eq!(env["data"]["resolution"], "week");
    // oldest first: the week of 2 Nov, then the week of 9 Nov
    let points = arr(&env["data"]["points"]);
    assert_eq!(points.len(), 2);
    assert_eq!(points[0]["date"], "2026-11-02");
    assert_eq!(points[0]["value"], json!(61.0));
    assert_eq!(points[0]["min"], json!(48.0));
    assert_eq!(points[0]["max"], json!(142.0));
    assert_eq!(points[1]["date"], "2026-11-09");
    assert_eq!(points[1]["value"], json!(63.67));
    assert_eq!(points[1]["min"], json!(55.0));
    assert_eq!(points[1]["max"], json!(175.0));
    // the stats follow the points: the lowest point min and the highest point max
    let stats = &env["data"]["stats"];
    assert_eq!(stats["min"], json!(48.0));
    assert_eq!(stats["max"], json!(175.0));
    Ok(())
}

#[tokio::test]
async fn trend_names_medication_annotations_it_withholds() -> R {
    let w = world().await?;
    let c = w
        .connect(&w.tok_scopes(scopes(&["read:summary", "read:labs"])).await?)
        .await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "LOINC:13457-7", "window": "all"}),
        )
        .await?
        .ok();
    assert!(strs(&env["withheld"]["by_scope"]).contains(&"records".to_string()));
    Ok(())
}

#[tokio::test]
async fn cgm_glucose_answers_to_its_names_and_loinc() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, 'nightscout', 'CGM') returning id",
    )
    .bind(pid)
    .fetch_one(&w.db.pool)
    .await?;
    sqlx::query(
        "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
         v_p10, v_p50, v_p90, coverage) values ($1, 'glucose_cgm', $2, 'day', '2026-11-01', 288, 70, 160, \
         104, 29952, 80, 100, 140, 1)",
    )
    .bind(pid)
    .bind(sid)
    .execute(&w.db.pool)
    .await?;
    let c = w.connect_real(&w.tok().await?).await?;
    for code in ["glucosa", "LOINC:99504-3"] {
        let env = c
            .call(
                "get_trend",
                json!({"profile": "alex", "code": code, "window": "all", "as_of": "2026-11-12"}),
            )
            .await?
            .ok();
        assert_eq!(env["data"]["name"], "glucose_cgm", "{code}");
        assert_eq!(env["data"]["unit"], "mg/dL", "{code}");
        assert_eq!(col(&env["data"]["points"], "value"), vec![json!(104.0)], "{code}");
    }
    let env = c
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "99504-3", "to": "2026-11-12"}),
        )
        .await?
        .ok();
    assert_eq!(env["data"]["resolved"]["metric"], "glucose_cgm");
    Ok(())
}

/// C-F8: `review_open` counts what the review list shows the same grant (ownhealth_mcp::review_shown,
/// the rule of GET /api/review): a held lab value with read:labs, a sensitive one with read:sensitive
/// too, a held Condition with read:records, and a failed job to anyone who reviews there.
#[tokio::test]
async fn status_counts_open_review_rows_it_may_read() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    for (kind, payload) in [
        (
            "candidate_row",
            json!({"observation": {"category": "laboratory", "sensitivity": []}}),
        ),
        (
            "candidate_row",
            json!({"observation": {"category": "laboratory", "sensitivity": ["sexual_health"]}}),
        ),
        (
            "fhir_unmapped",
            json!({"resource_type": "Condition", "resource": {"resourceType": "Condition", "code": {"text": "Asma"}}}),
        ),
        // a job that names no upload (a PDF import with no document shows to nobody)
        (
            "job_failed",
            json!({"kind": "normalize.rederive", "error": "unreadable"}),
        ),
    ] {
        sqlx::query(
            "insert into review_item (household_id, profile_id, kind, payload) \
             select household_id, id, $2, $3 from profile where id = $1",
        )
        .bind(pid)
        .bind(kind)
        .bind(payload)
        .execute(&w.db.pool)
        .await?;
    }
    let c = w.connect(&w.tok().await?).await?;
    let env = c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
    assert_eq!(env["data"]["review_open"], json!(4));
    for (granted, open) in [
        (&["read:summary", "read:labs"][..], 2),
        (&["read:summary", "read:labs", "read:sensitive"][..], 3),
        (&["read:summary", "read:records"][..], 2),
    ] {
        let c = w.connect(&w.tok_scopes(scopes(granted)).await?).await?;
        let env = c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
        assert_eq!(env["data"]["review_open"], json!(open), "{granted:?}");
    }
    // F-MCPCOUNT: the count reads the queue a batch at a time (review_shown::SCAN_BATCH, 200) and
    // counts past every batch: 450 more failed jobs make 454
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, payload) \
         select household_id, profile_id, kind, payload from review_item, generate_series(1, 450) g \
         where profile_id = $1 and kind = 'job_failed'",
    )
    .bind(pid)
    .execute(&w.db.pool)
    .await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
    assert_eq!(env["data"]["review_open"], json!(454));
    Ok(())
}

#[tokio::test]
async fn canonical_follows_the_token_unit_preference() -> R {
    let w = world().await?;
    let args = json!({"profile": "alex", "loinc": "13457-7", "detail": "full"});
    for (units, unit) in [("si", "mmol/L"), ("conventional", "mg/dL")] {
        let c = w
            .connect(
                &w.token(Tok {
                    units,
                    ..Tok::default()
                })
                .await?,
            )
            .await?;
        let found = arr(&c.call("search_observations", args.clone()).await?.ok()["data"]["results"]);
        let trend = c
            .call(
                "get_trend",
                json!({"profile": "alex", "code": "LOINC:13457-7", "window": "all"}),
            )
            .await?
            .ok();
        let units_seen: BTreeSet<String> = found
            .iter()
            .filter(|r| truthy(&r["canonical"]))
            .filter_map(|r| r["canonical"]["unit"].as_str().map(str::to_string))
            .collect();
        assert!(!found.is_empty());
        assert_eq!(units_seen, [unit.to_string()].into_iter().collect(), "{units}");
        assert_eq!(trend["data"]["canonical_unit"], unit);
        assert!(
            arr(&trend["data"]["points"])
                .iter()
                .all(|p| p.get("canonical").is_some())
        );
    }
    let c = w
        .connect(
            &w.token(Tok {
                units: "as_reported",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let found = arr(&c.call("search_observations", args).await?.ok()["data"]["results"]);
    assert!(!found.is_empty() && found.iter().all(|r| r.get("canonical").is_none_or(Value::is_null)));
    Ok(())
}

#[tokio::test]
async fn get_source_withholds_page_text_of_a_sensitive_document() -> R {
    let w = world().await?;
    let o = obs("VIH Ac", "1", Some("{index}"), "hiv_ab", None, "2026-09-14")
        .sensitive("sexual_health")
        .doc(w.doc_id);
    add_obs(&mut *w.conn().await?, w.pid("alex"), o, None).await?;
    let args = json!({"src_id": w.s("vitd"), "include_text": true});
    let c = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    let env = c.call("get_source", args.clone()).await?.ok();
    assert!(env["data"]["text"].is_null());
    assert!(strs(&env["withheld"]["by_scope"]).contains(&"sensitive".to_string()));
    assert!(env["data"].get("crop_url").is_none());
    let c = w.connect(&w.tok().await?).await?;
    let env = c.call("get_source", args).await?.ok();
    assert_eq!(env["data"]["text"]["text"], "Colesterol LDL");
    Ok(())
}

#[tokio::test]
async fn get_source_page_text_needs_every_category_on_the_page() -> R {
    let w = world().await?;
    // the page's document is a lab report, so read:labs opens the document; the facts on the page
    // decide the rest
    sqlx::query("update document set doc_type = 'lab_report' where id = $1")
        .bind(w.doc_id)
        .execute(&w.db.pool)
        .await?;
    let o = obs("Peso", "80", Some("kg"), "body_weight", Some("29463-7"), "2026-09-14")
        .category("vital-signs")
        .doc(w.doc_id);
    let src = region(w.pid("alex"), w.doc_id, w.boxes[0]);
    add_obs(&mut *w.conn().await?, w.pid("alex"), o, Some(src)).await?;
    let labs_only = ["read:summary", "read:labs", "read:documents_text"];
    let args = json!({"src_id": w.s("vitd"), "include_text": true});
    let c = w.connect(&w.tok_scopes(scopes(&labs_only)).await?).await?;
    let env = c.call("get_source", args.clone()).await?.ok();
    assert!(env["data"]["text"].is_null());
    assert_eq!(env["withheld"]["by_scope"], json!(["vitals"]));
    let mut more = scopes(&labs_only);
    more.insert("read:vitals".into());
    let c = w.connect(&w.tok_scopes(more).await?).await?;
    let env = c.call("get_source", args).await?.ok();
    assert_eq!(env["data"]["text"]["text"], "Colesterol LDL");
    Ok(())
}

#[tokio::test]
async fn get_source_text_of_a_pending_page_needs_every_category_and_the_genome_switch() -> R {
    let w = world().await?;
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, payload, document_id) \
         values ($1, $2, 'pending_document', '{\"pages\": [1]}'::jsonb, $3)",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(w.doc_id)
    .execute(&w.db.pool)
    .await?;
    let args = json!({"src_id": w.s("vitd"), "include_text": true});
    let c = w.connect(&w.tok_scopes(without(&["read:genome"])).await?).await?;
    let env = c.call("get_source", args.clone()).await?.ok();
    assert!(env["data"]["text"].is_null());
    assert!(strs(&env["withheld"]["by_scope"]).contains(&"genome".to_string()));
    let c = w.connect(&w.tok().await?).await?;
    let env = c.call("get_source", args.clone()).await?.ok();
    assert!(env["data"]["text"].is_null());
    assert_eq!(env["withheld"]["sensitive"], 1);
    sqlx::query("update profile set genome_sensitive_agents = true where id = $1")
        .bind(w.pid("alex"))
        .execute(&w.db.pool)
        .await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c.call("get_source", args).await?.ok();
    assert_eq!(env["data"]["text"]["text"], "Colesterol LDL");
    Ok(())
}

#[tokio::test]
async fn genomic_page_refuses_missing_scopes_before_consent() -> R {
    use ownhealth_core::access::{Principal, effective_permission, set_genome_switches, today};
    use ownhealth_mcp::gate::{PageRefusal, genome_gate, page_refusal};

    let w = world().await?;
    let profile = w.pid("alex");
    let mut conn = w.conn().await?;
    sqlx::query("update document set doc_type = 'genomics' where id = $1")
        .bind(w.doc_id)
        .execute(&mut *conn)
        .await?;
    set_genome_switches(&mut conn, profile, None, Some(false)).await?;
    let mut principal = Principal::session(w.family.user("alex"), w.family.household_id);
    for (scope, label) in [
        ("read:genome", "genome"),
        ("read:genome_raw", "genome_raw"),
        ("read:sensitive", "sensitive"),
    ] {
        principal.scopes = without(&[scope]);
        let perm = effective_permission(&mut conn, &principal, profile).await?;
        let gate = genome_gate(&perm, today(), 18);
        let refusal = page_refusal(&mut conn, &perm, gate, w.doc_id, 1).await?;
        assert_eq!(refusal, Some(PageRefusal::Scope(vec![label.into()])));
    }
    principal.scopes = all();
    let perm = effective_permission(&mut conn, &principal, profile).await?;
    let gate = genome_gate(&perm, today(), 18);
    assert_eq!(
        page_refusal(&mut conn, &perm, gate, w.doc_id, 1).await?,
        Some(PageRefusal::Sensitive)
    );
    Ok(())
}

#[tokio::test]
async fn get_source_text_of_a_minors_pending_page_is_withheld() -> R {
    let w = world().await?;
    let lucia = w.pid("lucia");
    w.exec(&format!(
        "update document set profile_id = '{lucia}' where id = '{}'",
        w.doc_id
    ))
    .await?;
    w.exec(&format!(
        "update profile set genome_sensitive_agents = true where id = '{lucia}'"
    ))
    .await?;
    let o = obs(
        "Hemoglobina",
        "13",
        Some("g/dL"),
        "hemoglobin",
        Some("718-7"),
        "2026-09-14",
    )
    .doc(w.doc_id);
    let sid = add_obs(
        &mut *w.conn().await?,
        lucia,
        o,
        Some(region(lucia, w.doc_id, w.boxes[0])),
    )
    .await?;
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, payload, document_id) \
         values ($1, $2, 'pending_document', '{}'::jsonb, $3)",
    )
    .bind(w.family.household_id)
    .bind(lucia)
    .bind(w.doc_id)
    .execute(&w.db.pool)
    .await?;
    let c = w
        .connect(
            &w.token(Tok {
                profiles: vec!["lucia"],
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let env = c
        .call("get_source", json!({"src_id": sid, "include_text": true}))
        .await?
        .ok();
    assert!(env["data"]["text"].is_null());
    assert_eq!(env["withheld"]["minor_rule"], 1);
    Ok(())
}

#[tokio::test]
async fn trend_stats_never_mix_a_point_without_a_canonical_value() -> R {
    let w = world().await?;
    let o = obs(
        "Colesterol LDL",
        "9999",
        Some("mg/dL"),
        "ldl_c",
        Some("13457-7"),
        "2026-10-20",
    )
    .printed("value_canonical", Value::Null)
    .printed("unit_canonical", Value::Null);
    add_obs(&mut *w.conn().await?, w.pid("alex"), o, None).await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "LOINC:13457-7", "window": "P6Y"}),
        )
        .await?
        .ok();
    let d = &env["data"];
    assert_eq!(d["resolution"], "raw");
    assert_eq!(arr(&d["points"]).len(), 9);
    assert_eq!(d["stats"]["n"], 8, "{}", d["stats"]);
    // The latest reading cannot enter the series. The preceding pair is no longer the latest change.
    assert_eq!(d["stats"].get("last_vs_previous_pct"), Some(&Value::Null));
    Ok(())
}

#[tokio::test]
async fn get_trend_carries_comparator() -> R {
    let w = world().await?;
    let o = obs(
        "Colesterol LDL",
        "10",
        Some("mg/dL"),
        "ldl_c",
        Some("13457-7"),
        "2026-10-21",
    )
    .printed("value_cmp", json!("<"))
    .printed("printed_value", json!("<10"));
    add_obs(&mut *w.conn().await?, w.pid("alex"), o, None).await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "LOINC:13457-7", "window": "P6Y"}),
        )
        .await?
        .ok();
    let pts = arr(&env["data"]["points"]);
    let last = pts.last().expect("last point");
    assert_eq!(last["cmp"], json!("<"), "{last}");
    // a censored result is a bound: it never enters the trend statistics
    let d = &env["data"];
    let measured = pts
        .iter()
        .filter(|p| p.get("cmp").is_none() && p.get("canonical").is_some())
        .count();
    assert_eq!(d["stats"]["n"], json!(measured), "{}", d["stats"]);
    let censored = pts
        .iter()
        .find(|p| p.get("cmp").is_some())
        .and_then(|p| p["canonical"].as_f64())
        .expect("censored point in the chart unit");
    assert!(
        d["stats"]["min"].as_f64().is_some_and(|m| m > censored),
        "{}",
        d["stats"]
    );
    assert_eq!(
        d["stats"].get("last_vs_previous_pct"),
        Some(&Value::Null),
        "{}",
        d["stats"]
    );
    Ok(())
}

#[tokio::test]
async fn get_trend_buckets_only_include_measured_rows() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let exact = obs(
        "Colesterol LDL",
        "100",
        Some("mg/dL"),
        "ldl_c",
        Some("13457-7"),
        "2026-10-19",
    );
    let src = add_obs(&mut conn, pid, exact, None).await?;
    let bound = obs(
        "Colesterol LDL",
        "10",
        Some("mg/dL"),
        "ldl_c",
        Some("13457-7"),
        "2026-10-21",
    )
    .printed("value_cmp", json!("<"))
    .printed("printed_value", json!("<10"));
    add_obs(&mut conn, pid, bound, None).await?;
    drop(conn);

    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "13457-7", "window": "P90D", "resolution": "month"}),
        )
        .await?
        .ok();
    let points = arr(&env["data"]["points"]);
    let october = points
        .iter()
        .find(|p| p["date"] == "2026-10-01")
        .expect("October bucket");
    assert_eq!(october["n"], 1, "{october}");
    assert_eq!(october["src"], src, "{october}");
    assert_eq!(october["min"], october["value"], "{october}");
    assert_eq!(october["max"], october["value"], "{october}");
    Ok(())
}

#[tokio::test]
async fn get_trend_bounds_do_not_choose_the_unit() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let exact = obs(
        "Synthetic marker",
        "2.7",
        Some("mmol/L"),
        "synthetic_marker",
        None,
        "2026-10-19",
    );
    add_obs(&mut conn, pid, exact, None).await?;
    for day in ["2026-10-20", "2026-10-21"] {
        let bound = obs("Synthetic marker", "10", Some("mg/dL"), "synthetic_marker", None, day)
            .printed("value_cmp", json!("<"))
            .printed("printed_value", json!("<10"));
        add_obs(&mut conn, pid, bound, None).await?;
    }
    drop(conn);

    let c = w
        .connect(
            &w.token(Tok {
                units: "as_reported",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "synthetic_marker", "window": "P90D", "resolution": "raw"}),
        )
        .await?
        .ok();
    let data = &env["data"];
    assert_eq!(arr(&data["points"]).len(), 3, "{data}");
    assert_eq!(data["canonical_unit"], "mmol/L", "{data}");
    assert_eq!(data["stats"]["n"], 1, "{data}");
    Ok(())
}

#[tokio::test]
async fn get_trend_bound_only_switch_adds_no_method_limitation() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    for (day, value, method, bound) in [
        ("2026-10-19", "90", "calculated", false),
        ("2026-10-20", "10", "direct", true),
        ("2026-10-21", "99", "calculated", false),
    ] {
        let mut o = obs("Synthetic marker", value, Some("mg/dL"), "synthetic_marker", None, day)
            .printed("method", json!(method));
        if bound {
            o = o
                .printed("value_cmp", json!("<"))
                .printed("printed_value", json!("<10"));
        }
        add_obs(&mut conn, pid, o, None).await?;
    }
    drop(conn);

    let c = w
        .connect(
            &w.token(Tok {
                units: "as_reported",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    for resolution in ["raw", "month"] {
        let env = c
            .call(
                "get_trend",
                json!({"profile": "alex", "code": "synthetic_marker", "window": "P90D", "resolution": resolution}),
            )
            .await?
            .ok();
        let points = arr(&env["data"]["points"]);
        assert!(!points.is_empty(), "{env}");
        if resolution == "raw" {
            assert_eq!(points[1]["cmp"], "<");
            assert_eq!(points[1]["method_change"], true);
            assert_eq!(env["data"]["stats"]["last_vs_previous_pct"], 10);
        }
        let limitations = strs(&env["limitations"]);
        assert!(
            !limitations.iter().any(|s| s.contains("method or lab")),
            "{resolution} {limitations:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn get_trend_keeps_same_day_readings_in_time_order() -> R {
    // Two synthetic readings on one day: 120 at 08:00, then 100 at 10:00.
    // The later one is stored first, so only the reading time gives the order.
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    for (value, at) in [
        ("100", "2026-10-20T10:00:00+00:00"),
        ("120", "2026-10-20T08:00:00+00:00"),
    ] {
        let o = obs(
            "Synthetic marker",
            value,
            Some("mg/dL"),
            "synthetic_marker",
            None,
            "2026-10-20",
        )
        .printed("effective_at", json!(at));
        add_obs(&mut conn, pid, o, None).await?;
    }
    drop(conn);

    let c = w
        .connect(
            &w.token(Tok {
                units: "as_reported",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "synthetic_marker", "window": "all", "resolution": "raw"}),
        )
        .await?
        .ok();
    let data = &env["data"];
    assert_eq!(col(&data["points"], "value"), vec![json!(120), json!(100)], "{data}");
    assert_eq!(data["stats"]["n"], 2, "{data}");
    assert_eq!(
        data["stats"]["last_vs_previous_pct"],
        json!(py_round_pct(100.0, 120.0)),
        "{data}"
    );
    assert_eq!(data["stats"]["last_vs_previous_pct"], -17, "{data}");
    Ok(())
}

#[tokio::test]
async fn get_trend_keeps_the_latest_readings_when_a_page_cuts_through_the_newest_day() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    // Auto resolution returns raw points for this series and uses the smaller page budget.
    for minute in 0..60 {
        for hour in 8..10 {
            let value = (hour - 8) * 60 + minute + 1;
            let o = obs(
                "Synthetic marker",
                &value.to_string(),
                Some("mg/dL"),
                "synthetic_marker",
                None,
                "2026-10-20",
            )
            .printed(
                "effective_at",
                json!(format!("2026-10-20T{hour:02}:{minute:02}:00+00:00")),
            );
            add_obs(&mut conn, pid, o, None).await?;
        }
    }
    drop(conn);

    let c = w
        .connect(
            &w.token(Tok {
                units: "as_reported",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let mut args = json!({"profile": "alex", "code": "synthetic_marker", "window": "all"});
    let env = c.call("get_trend", args.clone()).await?.ok();
    assert_eq!(env["data"]["resolution"], "raw", "{env}");
    assert_eq!(env["data"]["stats"]["n"], 120, "{env}");
    assert!(env["next_cursor"].is_string(), "{env}");
    let values = col(&env["data"]["points"], "value");
    assert!(!values.is_empty() && values.len() < 120, "{env}");
    assert_eq!(
        values,
        (121 - values.len()..=120).map(|value| json!(value)).collect::<Vec<_>>(),
        "{env}"
    );

    args["cursor"] = env["next_cursor"].clone();
    let next = c.call("get_trend", args).await?.ok();
    let next_values = col(&next["data"]["points"], "value");
    assert_eq!(next_values.last(), Some(&json!(120 - values.len())), "{next}");
    Ok(())
}

#[tokio::test]
async fn get_trend_gives_no_change_when_the_latest_result_is_text() -> R {
    let w = world().await?;
    let o = obs(
        "Colesterol LDL",
        "0",
        Some("mg/dL"),
        "ldl_c",
        Some("13457-7"),
        "2026-10-21",
    )
    .text("Negativo");
    add_obs(&mut *w.conn().await?, w.pid("alex"), o, None).await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "LOINC:13457-7", "window": "P6Y"}),
        )
        .await?
        .ok();
    let stats = &env["data"]["stats"];
    assert_eq!(stats.get("last_vs_previous_pct"), Some(&Value::Null), "{stats}");
    Ok(())
}

async fn source_audit_rows(
    pool: &sqlx::PgPool,
) -> Result<Vec<(Option<String>, Option<uuid::Uuid>, Option<i32>)>, sqlx::Error> {
    sqlx::query_as(
        "select result_kind, profile_id, rows_out from audit_event          where tool = 'get_source' order by id",
    )
    .fetch_all(pool)
    .await
}

async fn private_record_source(kind: &str) -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    let input = SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(None)
    };
    let src = create_src(&mut conn, &input).await?;
    let unlinked = create_src(&mut conn, &input).await?;

    let c = w.connect(&w.tok_scopes(scopes(&["read:records"])).await?).await?;
    let summary_only = w.connect(&w.tok_scopes(scopes(&["read:summary"])).await?).await?;
    let linked = json!({"src_id": src});
    let control = json!({"src_id": unlinked});
    let missing = json!({"src_id": "src_neverexisted"});
    for reader in [&c, &summary_only] {
        assert_eq!(
            reader.call("get_source", linked.clone()).await?.ok()["data"]["src_id"],
            src
        );
    }
    let expected_table = match kind {
        "directive" => {
            sqlx::query(
                "insert into care_directive (profile_id, title, body, src_id, sensitivity) \
                 values ($1, 'Synthetic directive', 'Synthetic preference', $2, array['mental_health'])",
            )
            .bind(alex)
            .bind(&src)
            .execute(&mut *conn)
            .await?;
            "care_directive"
        }
        "ordinary_directive" => {
            sqlx::query(
                "insert into care_directive (profile_id, title, body, src_id) \
                 values ($1, 'Synthetic directive', 'Synthetic preference', $2)",
            )
            .bind(alex)
            .bind(&src)
            .execute(&mut *conn)
            .await?;
            "care_directive"
        }
        "cycle" => {
            sqlx::query("insert into cycle_entry (profile_id, entry_date, src_id) values ($1, '2026-09-01', $2)")
                .bind(alex)
                .bind(&src)
                .execute(&mut *conn)
                .await?;
            "cycle_entry"
        }
        "cycle_interval" => {
            sqlx::query(
                "insert into cycle_interval (profile_id, start_on, end_on, end_precision, src_id) \
                 values ($1, '2026-09-01', '2026-09-05', 'day', $2)",
            )
            .bind(alex)
            .bind(&src)
            .execute(&mut *conn)
            .await?;
            "cycle_interval"
        }
        "cycle_link" => {
            let own = create_src(&mut conn, &input).await?;
            let entry: uuid::Uuid = sqlx::query_scalar(
                "insert into cycle_entry (profile_id, entry_date, src_id) values ($1, '2026-09-01', $2) returning id",
            )
            .bind(alex)
            .bind(&own)
            .fetch_one(&mut *conn)
            .await?;
            sqlx::query("insert into cycle_source_link (profile_id, entry_id, src_id) values ($1, $2, $3)")
                .bind(alex)
                .bind(entry)
                .bind(&src)
                .execute(&mut *conn)
                .await?;
            "cycle_entry"
        }
        _ => unreachable!("test record kind"),
    };

    let denied_readers: Vec<&common::Client> = if kind == "ordinary_directive" {
        vec![&summary_only]
    } else {
        vec![&c, &summary_only]
    };
    for reader in denied_readers {
        assert_eq!(
            reader.call("get_source", control.clone()).await?.ok()["data"]["src_id"],
            unlinked
        );
        let before = source_audit_rows(&w.db.pool).await?;
        let missing_err = reader.call("get_source", missing.clone()).await?.err();
        let after_missing = source_audit_rows(&w.db.pool).await?;
        assert_eq!(
            after_missing.len(),
            before.len() + 1,
            "missing source lookup must add one audit row"
        );
        let hidden_err = reader.call("get_source", linked.clone()).await?.err();
        let after_hidden = source_audit_rows(&w.db.pool).await?;
        assert_eq!(
            after_hidden.len(),
            after_missing.len() + 1,
            "hidden source lookup must add one audit row"
        );
        assert_eq!(hidden_err, missing_err);
        assert_eq!(
            &after_hidden[after_missing.len()..],
            &after_missing[before.len()..],
            "hidden source lookup must audit identically to a missing source"
        );
        assert!(
            after_hidden[after_missing.len()..]
                .iter()
                .all(|(rk, pid, rows)| rk.as_deref() != Some("ok") && pid.is_none() && *rows == Some(0))
        );
    }

    let sensitive_only = w
        .connect(&w.tok_scopes(scopes(&["read:summary", "read:sensitive"])).await?)
        .await?;
    let missing_err = sensitive_only.call("get_source", missing).await?.err();
    assert_eq!(
        sensitive_only.call("get_source", linked.clone()).await?.err(),
        missing_err
    );

    let authorized = if kind == "ordinary_directive" {
        c
    } else {
        w.connect(&w.tok_scopes(scopes(&["read:records", "read:sensitive"])).await?)
            .await?
    };
    let ok = authorized.call("get_source", linked).await?.ok();
    assert_eq!(ok["data"]["src_id"], src);
    assert_eq!(ok["data"]["status"], "current");
    if expected_table.is_empty() {
        assert!(ok["data"]["fact"].is_null(), "{ok}");
    } else {
        assert_eq!(ok["data"]["fact"]["table"], expected_table);
    }
    Ok(())
}

#[tokio::test]
async fn get_source_hides_sensitive_directive() -> R {
    private_record_source("directive").await
}

#[tokio::test]
async fn get_source_hides_ordinary_directive_without_read_records() -> R {
    private_record_source("ordinary_directive").await
}

#[tokio::test]
async fn get_source_hides_cycle_without_both_read_scopes() -> R {
    private_record_source("cycle").await
}

#[tokio::test]
async fn get_source_hides_cycle_interval_without_both_read_scopes() -> R {
    private_record_source("cycle_interval").await
}

#[tokio::test]
async fn get_source_hides_cycle_corroboration_without_both_read_scopes() -> R {
    private_record_source("cycle_link").await
}

#[tokio::test]
async fn get_source_hides_moved_document_and_its_page_text() -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let w = world().await?;
    let alex = w.pid("alex");
    let sam = w.pid("sam");
    let mut conn = w.conn().await?;
    let quote_src = create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            document_id: Some(w.doc_id),
            page_no: Some(1),
            bbox: Some(w.boxes[0]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;

    let c = w.connect(&w.tok().await?).await?;
    let before_move = c
        .call("get_source", json!({"src_id": quote_src, "include_text": true}))
        .await?
        .ok();
    assert_eq!(before_move["data"]["src_id"], quote_src);
    assert_eq!(before_move["data"]["text"]["text"], "Colesterol LDL");

    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(sam)
        .bind(w.doc_id)
        .execute(&mut *conn)
        .await?;

    for include_text in [false, true] {
        let before = source_audit_rows(&w.db.pool).await?;
        let missing_err = c
            .call(
                "get_source",
                json!({"src_id": "src_neverexisted", "include_text": include_text}),
            )
            .await?
            .err();
        let after_missing = source_audit_rows(&w.db.pool).await?;
        assert_eq!(
            after_missing.len(),
            before.len() + 1,
            "missing source lookup must add one audit row"
        );
        let moved_err = c
            .call("get_source", json!({"src_id": quote_src, "include_text": include_text}))
            .await?
            .err();
        let after_moved = source_audit_rows(&w.db.pool).await?;
        assert_eq!(
            after_moved.len(),
            after_missing.len() + 1,
            "moved source lookup must add one audit row"
        );
        assert_eq!(moved_err, missing_err);
        assert_eq!(
            &after_moved[after_missing.len()..],
            &after_missing[before.len()..],
            "moved document lookup must audit identically to a missing source"
        );
        assert!(
            after_moved[after_missing.len()..]
                .iter()
                .all(|(rk, pid, rows)| rk.as_deref() != Some("ok") && pid.is_none() && *rows == Some(0))
        );
    }
    Ok(())
}

#[tokio::test]
async fn get_source_hides_superseded_by_and_reason_for_hidden_successor() -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    let v1_src = create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(None)
        },
    )
    .await?;
    let v2_src = create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(None)
        },
    )
    .await?;
    let v1_id: uuid::Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, title, author_kind, body, src_id, status, status_reason)          values ($1, 'note', 'Initial', 'person', 'Plain text', $2, 'superseded', 'Sensitive diagnosis update')          returning id",
    )
    .bind(alex)
    .bind(&v1_src)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "insert into note (profile_id, kind, title, author_kind, body, src_id, supersedes, sensitivity)          values ($1, 'note', 'Updated', 'person', 'Protected text', $2, $3, array['mental_health'])",
    )
    .bind(alex)
    .bind(&v2_src)
    .bind(v1_id)
    .execute(&mut *conn)
    .await?;

    let limited = w
        .connect(&w.tok_scopes(scopes(&["read:summary", "read:records"])).await?)
        .await?;
    let env = limited.call("get_source", json!({"src_id": v1_src})).await?.ok();
    assert_eq!(env["data"]["status"], "superseded");
    assert!(env["data"].get("superseded_by").is_none(), "{env}");
    assert!(env["data"].get("reason").is_none(), "{env}");

    let full = w
        .connect(
            &w.tok_scopes(scopes(&["read:summary", "read:records", "read:sensitive"]))
                .await?,
        )
        .await?;
    let env = full.call("get_source", json!({"src_id": v1_src})).await?.ok();
    assert_eq!(env["data"]["superseded_by"], v2_src);
    assert_eq!(env["data"]["reason"]["text"], "Sensitive diagnosis update");
    Ok(())
}

#[tokio::test]
async fn get_source_hides_same_profile_lab_citation_without_read_labs() -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    sqlx::query("update document set doc_type = 'lab_report' where id = $1")
        .bind(w.doc_id)
        .execute(&mut *conn)
        .await?;
    let quote_src = create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            document_id: Some(w.doc_id),
            page_no: Some(1),
            bbox: Some(w.boxes[0]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    drop(conn);

    let no_labs = w
        .connect(&w.tok_scopes(scopes(&["read:summary", "read:records"])).await?)
        .await?;
    for include_text in [false, true] {
        let missing = no_labs
            .call(
                "get_source",
                json!({"src_id": "src_neverexisted", "include_text": include_text}),
            )
            .await?
            .err();
        let hidden = no_labs
            .call("get_source", json!({"src_id": quote_src, "include_text": include_text}))
            .await?
            .err();
        assert_eq!(hidden, missing);
    }

    let with_labs = w.connect(&w.tok().await?).await?;
    let ok = with_labs.call("get_source", json!({"src_id": quote_src})).await?.ok();
    assert_eq!(ok["data"]["src_id"], quote_src);
    Ok(())
}

#[tokio::test]
async fn cr287_get_source_uses_the_households_age_of_majority() -> R {
    let w = world().await?;
    sqlx::query("update profile set birth_date = (current_date - interval '19 years')::date where id = $1")
        .bind(w.pid("alex"))
        .execute(&w.db.pool)
        .await?;
    let c = w.connect(&w.tok().await?).await?;
    let args = json!({"src_id": w.s("hfe")});
    assert_eq!(
        c.call("get_source", args.clone()).await?.ok()["data"]["fact"]["category"],
        "carrier"
    );

    sqlx::query(
        "insert into household_setting (household_id, key, value) values ($1, 'age_of_majority', '21'::jsonb) \
         on conflict (household_id, key) do update set value = excluded.value",
    )
    .bind(w.family.household_id)
    .execute(&w.db.pool)
    .await?;
    assert_eq!(c.call("get_source", args).await?.err()["code"], "unknown");

    // The threshold also applies to page text in an otherwise visible source.
    w.set_switch("alex", true).await?;
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, payload, document_id) \
         values ($1, $2, 'pending_document', '{\"pages\": [1]}'::jsonb, $3)",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(w.doc_id)
    .execute(&w.db.pool)
    .await?;
    let pending = c
        .call("get_source", json!({"src_id": w.s("vitd"), "include_text": true}))
        .await?
        .ok();
    assert!(pending["data"]["text"].is_null(), "{pending}");
    assert_eq!(pending["withheld"]["minor_rule"], 1);
    Ok(())
}

#[tokio::test]
async fn get_trend_auto_keeps_a_history_of_bounds_as_raw_points() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let start = today() - chrono::Days::new(121);
    // one more than MAX_POINTS, every one a bound
    for i in 0..121 {
        let day = (start + chrono::Days::new(i)).to_string();
        let bound = obs("Synthetic marker", "5", Some("mg/dL"), "synthetic_marker", None, &day)
            .printed("value_cmp", json!("<"))
            .printed("printed_value", json!("<5"));
        add_obs(&mut conn, pid, bound, None).await?;
    }
    drop(conn);
    let c = w.connect(&w.tok().await?).await?;
    let mut args = json!({"profile": "alex", "code": "synthetic_marker", "window": "P1Y"});
    let mut points = Vec::new();
    // the points come in pages under the response budget
    for _ in 0..20 {
        let env = c.call("get_trend", args.clone()).await?.ok();
        let data = &env["data"];
        assert_eq!(data["resolution"], "raw", "{data}");
        points.extend(arr(&data["points"]));
        if env["next_cursor"].is_null() {
            break;
        }
        args["cursor"] = env["next_cursor"].clone();
    }
    assert_eq!(points.len(), 121);
    assert!(points.iter().all(|p| p["cmp"] == "<"));
    Ok(())
}

#[tokio::test]
async fn get_trend_auto_keeps_a_history_of_text_results_as_raw_points() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let start = today() - chrono::Days::new(121);
    // one more than MAX_POINTS, every one a text result with no number to average
    for i in 0..121 {
        let day = (start + chrono::Days::new(i)).to_string();
        add_obs(
            &mut conn,
            pid,
            obs("Synthetic marker", "0", None, "synthetic_marker", None, &day).text("Positivo"),
            None,
        )
        .await?;
    }
    drop(conn);
    let c = w.connect(&w.tok().await?).await?;
    let mut args = json!({"profile": "alex", "code": "synthetic_marker", "window": "P1Y"});
    let mut points = Vec::new();
    for _ in 0..20 {
        let env = c.call("get_trend", args.clone()).await?.ok();
        let data = &env["data"];
        assert_eq!(data["resolution"], "raw", "{data}");
        points.extend(arr(&data["points"]));
        if env["next_cursor"].is_null() {
            break;
        }
        args["cursor"] = env["next_cursor"].clone();
    }
    assert_eq!(points.len(), 121);
    Ok(())
}

#[tokio::test]
async fn get_trend_auto_keeps_bounds_separate_from_monthly_averages() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let start = today() - chrono::Days::new(122);
    for i in 0..121 {
        let day = (start + chrono::Days::new(i)).to_string();
        let reading = obs("Synthetic marker", "10", Some("mg/dL"), "synthetic_marker", None, &day);
        add_obs(&mut conn, pid, reading, None).await?;
    }
    let day = (today() - chrono::Days::new(1)).to_string();
    let bound = obs("Synthetic marker", "5", Some("mg/dL"), "synthetic_marker", None, &day)
        .printed("value_cmp", json!("<"))
        .printed("printed_value", json!("<5"));
    add_obs(&mut conn, pid, bound, None).await?;
    drop(conn);

    let c = w
        .connect(
            &w.token(Tok {
                units: "as_reported",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let env = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "synthetic_marker", "window": "all"}),
        )
        .await?
        .ok();
    let data = &env["data"];
    assert_eq!(data["resolution"], "month", "{env}");
    let points = arr(&data["points"]);
    assert_eq!(points.last().map(|p| &p["cmp"]), Some(&json!("<")), "{env}");
    assert_eq!(points.last().map(|p| &p["date"]), Some(&json!(day)), "{env}");
    let buckets = points.iter().filter(|p| p.get("cmp").is_none());
    assert_eq!(
        buckets.clone().filter_map(|p| p["n"].as_i64()).sum::<i64>(),
        121,
        "{env}"
    );
    assert!(buckets.clone().all(|p| p["value"] == 10.0), "{env}");
    assert_eq!(data["stats"]["n"], buckets.count(), "{env}");
    assert!(arr(&env["limitations"]).contains(&json!("Bound results are listed separately from averages.")));
    Ok(())
}

/// Move the world's lab report from alex to `to` the way a move does: lock the change, withdraw the
/// facts read from it, then hand the row to the new owner.
async fn move_lab_report(w: &World, to: Uuid) -> R {
    use ownhealth_ingest_structured::retract::{WithdrawOp, retract_locked_document_facts};
    let mut tx = w.db.pool.begin().await?;
    let locked = ownhealth_core::review_locks::lock_document_for_change(&mut tx, w.doc_id, Some(to)).await?;
    retract_locked_document_facts(
        &mut tx,
        w.doc_id,
        "document moved to another profile",
        &locked,
        true,
        WithdrawOp::Move,
    )
    .await?;
    sqlx::query("update document set profile_id = $1, identity_match = null where id = $2")
        .bind(to)
        .bind(w.doc_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn page_refusal_for(
    w: &World,
    who: &str,
    scopes: ownhealth_core::access::Scopes,
) -> anyhow::Result<Option<ownhealth_mcp::gate::PageRefusal>> {
    use ownhealth_core::access::{Principal, effective_permission, today};
    let mut conn = w.conn().await?;
    let mut principal = Principal::session(w.family.user(who), w.family.household_id);
    principal.scopes = scopes;
    let perm = effective_permission(&mut conn, &principal, w.pid(who)).await?;
    let gate = ownhealth_mcp::gate::genome_gate(&perm, today(), 18);
    Ok(ownhealth_mcp::gate::page_refusal(&mut conn, &perm, gate, w.doc_id, 1).await?)
}

#[tokio::test]
async fn a_moved_documents_page_reads_for_its_new_owner_and_not_its_former_one() -> R {
    use ownhealth_mcp::gate::PageRefusal;
    let w = world().await?;
    let sam = w.pid("sam");
    // before the move the page is alex's, and sam is refused it
    assert_eq!(page_refusal_for(&w, "sam", all()).await?, Some(PageRefusal::Foreign));
    assert_eq!(page_refusal_for(&w, "alex", all()).await?, None);
    move_lab_report(&w, sam).await?;
    // the former owner's sources stay, for provenance
    let kept: i64 =
        sqlx::query_scalar("select count(*) from src where document_id = $1 and page_no = 1 and profile_id = $2")
            .bind(w.doc_id)
            .bind(w.pid("alex"))
            .fetch_one(&w.db.pool)
            .await?;
    assert_eq!(kept, 2);
    // the former owner cannot read the page any more
    assert_eq!(page_refusal_for(&w, "alex", all()).await?, Some(PageRefusal::Foreign));
    // until the new owner's import reads it, the page is unread: it needs every category and the
    // switch that lets agents read sensitive data
    assert_eq!(page_refusal_for(&w, "sam", all()).await?, Some(PageRefusal::Sensitive));
    w.set_switch("sam", true).await?;
    assert_eq!(page_refusal_for(&w, "sam", all()).await?, None);
    assert_eq!(
        page_refusal_for(&w, "sam", without(&["read:genome"])).await?,
        Some(PageRefusal::Scope(vec!["genome".into()]))
    );
    // once the new owner's import grounds its own rows there, the labs scope is enough
    let mut c = w.conn().await?;
    let o = obs(
        "Vitamina D",
        "24",
        Some("ng/mL"),
        "vitamin_d_25oh",
        Some("62292-8"),
        "2026-09-14",
    )
    .doc(w.doc_id);
    add_obs(&mut c, sam, o, Some(region(sam, w.doc_id, w.boxes[1]))).await?;
    drop(c);
    assert_eq!(page_refusal_for(&w, "sam", without(&["read:genome"])).await?, None);
    Ok(())
}

#[tokio::test]
async fn a_former_owners_source_that_still_backs_a_live_fact_keeps_the_page_refused() -> R {
    use ownhealth_mcp::gate::PageRefusal;
    let w = world().await?;
    let sam = w.pid("sam");
    move_lab_report(&w, sam).await?;
    w.set_switch("sam", true).await?;
    assert_eq!(page_refusal_for(&w, "sam", all()).await?, None);
    // a live fact of alex's still cites the page: the page is not sam's alone to read. A retracted
    // fact cannot come back, so the live one is a fresh copy of it on the same source.
    let cols: Vec<String> = sqlx::query_scalar(
        "select column_name::text from information_schema.columns \
         where table_schema = current_schema() and table_name = 'observation' and is_generated = 'NEVER' \
         and column_name not in ('id', 'status', 'status_reason', 'supersedes', 'superseded_at') \
         order by ordinal_position",
    )
    .fetch_all(&w.db.pool)
    .await?;
    let cols = cols.join(", ");
    let copied = sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into observation ({cols}) select {cols} from observation where src_id = $1 and profile_id = $2 limit 1"
    )))
    .bind(w.s("vitd"))
    .bind(w.pid("alex"))
    .execute(&w.db.pool)
    .await?;
    assert_eq!(copied.rows_affected(), 1);
    assert_eq!(page_refusal_for(&w, "sam", all()).await?, Some(PageRefusal::Foreign));
    Ok(())
}

#[tokio::test]
async fn every_table_of_facts_with_a_source_and_a_status_counts_as_a_live_fact() -> R {
    let w = world().await?;
    let schema: BTreeSet<String> = sqlx::query_scalar(
        "select c.table_name::text from information_schema.columns c \
         where c.table_schema = current_schema() and c.column_name = 'src_id' \
         and exists (select 1 from information_schema.columns s where s.table_schema = c.table_schema \
                     and s.table_name = c.table_name and s.column_name = 'status')",
    )
    .fetch_all(&w.db.pool)
    .await?
    .into_iter()
    .collect();
    let listed: BTreeSet<String> = ownhealth_mcp::gate::FACT_TABLES.iter().map(|t| t.to_string()).collect();
    // views that expose a table's facts again (the access views of relatives) are covered by their table
    let views: BTreeSet<String> = sqlx::query_scalar(
        "select table_name::text from information_schema.views where table_schema = current_schema()",
    )
    .fetch_all(&w.db.pool)
    .await?
    .into_iter()
    .collect();
    let missing: Vec<_> = schema.difference(&listed).filter(|t| !views.contains(*t)).collect();
    assert!(
        missing.is_empty(),
        "tables of facts gate::FACT_TABLES leaves out: {missing:?}"
    );
    assert!(
        listed.is_subset(&schema),
        "gate::FACT_TABLES names a relation without src_id and status"
    );
    Ok(())
}

/// Issue 532: limits for another sex or age are not this person's range. An agent reads the result with
/// no flag and no limits to judge it by, and the range as the lab wrote it.
#[tokio::test]
async fn limits_that_do_not_fit_the_person_are_never_given_as_the_range() -> R {
    let w = world().await?;
    let mut tx = w.db.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    let changed = sqlx::query(
        "update observation set interpretation = null, printed_flag = null, printed_ref_range = 'Women: < 130', \
         ref_basis = '{\"source\": \"printed\", \"unit\": \"mg/dL\", \"lang\": \"en\", \"unfit\": true}' where src_id = $1",
    )
    .bind(w.s("ldl_latest"))
    .execute(&mut *tx)
    .await?;
    assert_eq!(changed.rows_affected(), 1);
    tx.commit().await?;
    let c = w.connect(&w.tok().await?).await?;
    let query = json!({"profile": "alex", "query": "Colesterol LDL"});
    let env = c.call("search_observations", query).await?.ok();
    let row = &arr(&env["data"]["results"])[0];
    assert_eq!(row["src"], json!(w.s("ldl_latest")));
    assert!(row.get("range").is_none() && row.get("flag").is_none(), "{row}");
    assert_eq!(row["printed_range"]["text"], "Women: < 130", "{row}");
    Ok(())
}
