//! Cycle history over REST: stored periods, the history view that keeps the daily log and the
//! periods apart, the CSV import with its preview, the CSV export, and the access rule (read:records
//! and read:sensitive on one grant) on every route. All data is synthetic (`fixtures/cycle`).

use anyhow::Context;
use axum::body::Body;
use http::{Method, Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

const TRACKER: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../fixtures/cycle/tracker-export.csv"
));
const REMEMBERED: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../fixtures/cycle/remembered-periods.csv"
));
const NEEDS_ATTENTION: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../fixtures/cycle/needs-attention.csv"
));

struct App {
    _db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    family: Family,
}

async fn app() -> anyhow::Result<App> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?;
    Ok(App {
        _db: db,
        _dir: dir,
        rt,
        family,
    })
}

async fn raw(
    a: &App,
    user: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> anyhow::Result<(StatusCode, Vec<u8>, String)> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user(user), None, None, "passkey").await?;
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("{COOKIE}={secret}"));
    let body = match body {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let res = ownhealth_api::router()
        .with_state(a.rt.clone())
        .oneshot(builder.body(body)?)
        .await?;
    let status = res.status();
    let kind = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    Ok((status, bytes.to_vec(), kind))
}

async fn req(
    a: &App,
    user: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> anyhow::Result<(StatusCode, Value)> {
    let (status, bytes, _) = raw(a, user, method, uri, body).await?;
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).with_context(|| format!("{uri} returned invalid JSON ({status})"))?
    };
    Ok((status, body))
}

async fn get(a: &App, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
    req(a, "alex", Method::GET, uri, None).await
}

async fn post(a: &App, uri: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
    req(a, "alex", Method::POST, uri, Some(body)).await
}

async fn preview(a: &App, csv: &str) -> anyhow::Result<Value> {
    let (s, plan) = post(
        a,
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "cycle.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{plan}");
    Ok(plan)
}

/// Preview, then import with these choices.
async fn import(a: &App, csv: &str, resolutions: Value, reason: Option<&str>) -> anyhow::Result<(StatusCode, Value)> {
    let plan = preview(a, csv).await?;
    post(
        a,
        "/profiles/alex/cycle/import",
        json!({
            "csv": csv,
            "filename": "cycle.csv",
            "fingerprint": plan["fingerprint"],
            "resolutions": resolutions,
            "reason": reason,
        }),
    )
    .await
}

async fn count(a: &App, sql: &str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .bind(a.family.profile("alex"))
        .fetch_one(&a.rt.pool)
        .await?)
}

fn actions(plan: &Value) -> Vec<String> {
    plan["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| r["action"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn a_period_is_stored_corrected_and_retracted_and_never_overlaps_another() -> R {
    let a = app().await?;
    let base = "/profiles/alex/cycle/intervals";
    let (s, first) = post(&a, base, json!({"start_on": "2026-09-01", "end_on": "2026-09-05"})).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    assert_eq!(first["start_precision"], "day");
    assert_eq!(first["end_precision"], "day");
    assert_eq!(first["classification"], "reported");

    let (s, body) = post(&a, base, json!({"start_on": "2026-09-04", "end_on": "2026-09-10"})).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("2026-09-01"), "{body}");

    let (s, body) = post(&a, base, json!({"start_on": "2026-08-15", "start_precision": "month"})).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("start_precision"), "{body}");

    let (s, body) = post(&a, base, json!({"start_on": "2026-07-01", "end_precision": "day"})).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let id = first["id"].as_str().context("id")?;
    let (s, fixed) = post(
        &a,
        &format!("{base}/{id}/correct"),
        json!({"start_on": "2026-09-01", "end_on": "2026-09-06", "reason": "The last day was later"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{fixed}");
    let new_id = fixed["id"].as_str().context("id")?;
    let (s, detail) = get(&a, &format!("{base}/{new_id}")).await?;
    assert_eq!(s, StatusCode::OK, "{detail}");
    let versions = detail["versions"].as_array().context("versions")?;
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[1]["lifecycle"], "superseded");
    assert_eq!(versions[1]["end_on"], "2026-09-05");

    let (s, _) = post(
        &a,
        &format!("{base}/{new_id}/retract"),
        json!({"reason": "Entered twice"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK);
    let (_, list) = get(&a, base).await?;
    assert_eq!(list["items"], json!([]));
    let (_, all) = get(&a, &format!("{base}?lifecycle=all")).await?;
    assert_eq!(all["items"].as_array().map(Vec::len), Some(2));
    Ok(())
}

#[tokio::test]
async fn the_history_keeps_logged_days_and_periods_apart_and_counts_unknown_days() -> R {
    let a = app().await?;
    for (date, flow) in [("2026-09-01", "heavy"), ("2026-09-02", "medium")] {
        let (s, body) = post(&a, "/profiles/alex/cycle", json!({"date": date, "flow": flow})).await?;
        assert_eq!(s, StatusCode::CREATED, "{body}");
    }
    for (start, end) in [("2026-09-01", "2026-09-05"), ("2026-08-04", "2026-08-08")] {
        let (s, body) = post(
            &a,
            "/profiles/alex/cycle/intervals",
            json!({"start_on": start, "end_on": end, "classification": "recorded"}),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{body}");
    }
    let (s, h) = get(
        &a,
        "/profiles/alex/cycle/history?from=2026-09-01&to=2026-09-10&as_of=2026-09-10",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{h}");
    assert_eq!(
        h["coverage"],
        json!({"days": 10, "logged": 2, "in_period_only": 3, "unknown": 5})
    );
    assert_eq!(h["entries"].as_array().map(Vec::len), Some(2));
    assert_eq!(h["intervals"].as_array().map(Vec::len), Some(1));
    assert_eq!(h["period_cycles"][0]["length_days"], 28);
    assert_eq!(h["period_cycles"][0]["gap"], false);
    // The period added no daily rows.
    assert_eq!(
        count(&a, "select count(*) from cycle_entry where profile_id = $1").await?,
        2
    );
    Ok(())
}

#[tokio::test]
async fn an_import_keeps_day_and_period_rows_apart_and_a_second_run_changes_nothing() -> R {
    let a = app().await?;
    let plan = preview(&a, TRACKER).await?;
    assert_eq!(plan["counts"]["days"], 4);
    assert_eq!(plan["counts"]["periods"], 2);
    assert_eq!(plan["counts"]["new"], 6);
    assert_eq!(
        count(&a, "select count(*) from cycle_entry where profile_id = $1").await?,
        0,
        "a preview stores nothing"
    );

    let (s, done) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    assert_eq!(done["outcome"]["days_added"], 4);
    assert_eq!(done["outcome"]["periods_added"], 2);
    // 2026-09-04 is inside an imported period but has no day row: it stays not logged.
    assert_eq!(
        count(&a, "select count(*) from cycle_entry where profile_id = $1").await?,
        4
    );
    assert_eq!(
        count(
            &a,
            "select count(*) from cycle_entry where profile_id = $1 and entry_date = '2026-09-04'"
        )
        .await?,
        0
    );

    let doc: Uuid = done["document_id"].as_str().context("document")?.parse()?;
    let (cycle_flag, sensitive, kind, import_ref): (Option<String>, Option<String>, String, Option<String>) =
        sqlx::query_as(
            "select d.flags->>'cycle_csv', d.flags->>'sensitive', s.kind, s.import_ref \
             from cycle_entry e join src s on s.id = e.src_id join document d on d.id = s.document_id \
             where e.profile_id = $1 and e.entry_date = '2026-09-01'",
        )
        .bind(a.family.profile("alex"))
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(
        (cycle_flag.as_deref(), sensitive.as_deref()),
        (Some("true"), Some("true"))
    );
    assert_eq!((kind.as_str(), import_ref.as_deref()), ("manual", Some("item:d-0901")));
    // The stored original is no record: the timeline, gaps and Due evidence leave it out.
    let sql = format!(
        "select count(*) from document d where d.id = $1 and {}",
        ownhealth_core::documents::record_document_sql("d")
    );
    let shown: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(shown, 0);

    let again = preview(&a, TRACKER).await?;
    assert_eq!(actions(&again), vec!["unchanged"; 6]);
    let (s, done) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::OK, "{done}");
    assert_eq!(done["document_id"], Value::Null);
    assert_eq!(done["outcome"]["unchanged"], 6);
    assert_eq!(
        count(&a, "select count(*) from cycle_entry where profile_id = $1").await?,
        4
    );
    Ok(())
}

#[tokio::test]
async fn a_matching_row_links_its_source_and_a_differing_row_waits_for_a_choice() -> R {
    let a = app().await?;
    let (s, _) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    let other = "date,flow,pain,symptoms,note\n2026-09-02,medium,4,cramps,\n2026-09-03,heavy,,headache,\n";
    let plan = preview(&a, other).await?;
    assert_eq!(actions(&plan), vec!["corroborate", "conflict"]);
    assert_eq!(plan["rows"][1]["existing"]["flow"], "light");

    // Nothing chosen: the match links, the difference stays as it was.
    let (s, done) = import(&a, other, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    assert_eq!(done["outcome"]["linked"], 1);
    assert_eq!(done["outcome"]["unresolved"], 1);
    assert_eq!(
        count(&a, "select count(*) from cycle_source_link where profile_id = $1").await?,
        1
    );

    let (s, body) = import(&a, other, json!({"3": "replace"}), None).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("reason"), "{body}");
    let (s, body) = import(&a, other, json!({"2": "replace"}), Some("From the other app")).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (s, done) = import(&a, other, json!({"3": "replace"}), Some("From the other app")).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    assert_eq!(done["outcome"]["days_replaced"], 1);
    let flow: String = sqlx::query_scalar(
        "select flow from cycle_entry where profile_id = $1 and entry_date = '2026-09-03' and status = 'current'",
    )
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(flow, "heavy");
    let id: Uuid = sqlx::query_scalar(
        "select id from cycle_entry where profile_id = $1 and entry_date = '2026-09-03' and status = 'current'",
    )
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    let (s, versions) = get(&a, &format!("/profiles/alex/cycle/{id}/versions")).await?;
    assert_eq!(s, StatusCode::OK, "{versions}");
    assert_eq!(versions["versions"].as_array().map(Vec::len), Some(2));
    assert_eq!(versions["versions"][1]["status_reason"], "From the other app");
    Ok(())
}

#[tokio::test]
async fn an_import_refuses_a_preview_that_went_stale() -> R {
    let a = app().await?;
    let plan = preview(&a, TRACKER).await?;
    let (s, _) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-09-02", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED);
    let (s, body) = post(
        &a,
        "/profiles/alex/cycle/import",
        json!({"csv": TRACKER, "fingerprint": plan["fingerprint"]}),
    )
    .await?;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "stale_preview", "{body}");
    assert_eq!(
        count(&a, "select count(*) from cycle_entry where profile_id = $1").await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn coarse_and_open_periods_keep_their_precision_and_never_count_as_known_days() -> R {
    let a = app().await?;
    let (s, done) = import(&a, REMEMBERED, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    assert_eq!(done["outcome"]["periods_added"], 4);
    let (_, list) = get(&a, "/profiles/alex/cycle/intervals").await?;
    let by_start = |start: &str| {
        list["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| i["start_on"] == start)
            .cloned()
            .unwrap_or_default()
    };
    let november = by_start("2025-11-01");
    assert_eq!(
        (
            &november["end_on"],
            &november["start_precision"],
            &november["end_precision"]
        ),
        (&json!("2025-11-30"), &json!("month"), &json!("month"))
    );
    let open = by_start("2026-01-03");
    assert_eq!((&open["end_on"], &open["end_precision"]), (&Value::Null, &Value::Null));
    assert_eq!(by_start("2019-01-01")["end_on"], "2019-12-31");

    let (_, h) = get(
        &a,
        "/profiles/alex/cycle/history?from=2025-11-01&to=2025-12-31&as_of=2026-02-01",
    )
    .await?;
    // Only the December period is known to the day.
    assert_eq!(h["coverage"]["in_period_only"], 5);
    assert_eq!(h["coverage"]["logged"], 0);
    assert_eq!(h["period_cycles"][0]["uncertain"], true);
    Ok(())
}

#[tokio::test]
async fn a_preview_names_each_problem_and_what_it_left_out() -> R {
    let a = app().await?;
    let plan = preview(&a, NEEDS_ATTENTION).await?;
    assert_eq!(plan["unknown_columns"], json!(["mood"]));
    assert_eq!(actions(&plan), vec!["invalid"; 5]);
    let codes = |i: usize| -> Vec<String> {
        plan["rows"][i]["problems"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| p["code"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    assert_eq!(codes(0), vec!["bad_flow", "bad_pain", "unknown_symptom"]);
    assert_eq!(codes(1), vec!["duplicate_date"]);
    assert_eq!(plan["rows"][1]["ignored"], json!(["start"]));
    assert_eq!(codes(2), vec!["overlap_in_file"]);
    assert_eq!(plan["rows"][2]["ignored"], json!(["flow"]));
    assert_eq!(codes(4), vec!["duplicate_date"]);
    assert!(
        plan["rows"][0]["problems"][0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("none, spotting, light, medium, heavy")
    );
    let (s, body) = post(
        &a,
        "/profiles/alex/cycle/import/preview",
        json!({"csv": "flow,pain\nlight,2\n"}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    Ok(())
}

#[tokio::test]
async fn the_export_reads_back_as_unchanged() -> R {
    let a = app().await?;
    import(&a, TRACKER, json!({}), None).await?;
    import(&a, REMEMBERED, json!({}), None).await?;
    let (s, bytes, kind) = raw(&a, "alex", Method::GET, "/profiles/alex/cycle/export", None).await?;
    assert_eq!(s, StatusCode::OK);
    assert!(kind.starts_with("text/csv"), "{kind}");
    let text = String::from_utf8(bytes)?;
    assert!(text.starts_with("record,date,flow,pain,symptoms,note,start,end,date_basis,item_id\n"));
    assert!(text.contains("period,,,,,,2025-11,2025-11,reported,"), "{text}");
    let plan = preview(&a, &text).await?;
    assert_eq!(actions(&plan), vec!["unchanged"; 10]);
    Ok(())
}

#[tokio::test]
async fn every_cycle_route_needs_both_read_scopes_on_one_grant() -> R {
    let a = app().await?;
    import(&a, TRACKER, json!({}), None).await?;
    sqlx::query(
        "insert into profile_grant (user_id, profile_id, role, categories) \
         values ($1, $2, 'caregiver', array['read:summary', 'read:records', 'write:propose']) \
         on conflict (user_id, profile_id) do update \
         set role = 'caregiver', categories = array['read:summary', 'read:records', 'write:propose']",
    )
    .bind(a.family.user("sam"))
    .bind(a.family.profile("alex"))
    .execute(&a.rt.pool)
    .await?;
    for uri in [
        "/profiles/alex/cycle/history",
        "/profiles/alex/cycle/intervals",
        "/profiles/alex/cycle/export",
    ] {
        let (s, _, _) = raw(&a, "sam", Method::GET, uri, None).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{uri}");
    }
    let (s, _) = req(
        &a,
        "sam",
        Method::POST,
        "/profiles/alex/cycle/import/preview",
        Some(json!({"csv": TRACKER})),
    )
    .await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn cycle_data_stays_out_of_the_status_and_dashboard_summaries() -> R {
    let a = app().await?;
    import(&a, TRACKER, json!({}), None).await?;
    for uri in ["/profiles/alex/status", "/profiles/alex/dashboard"] {
        let (s, body) = get(&a, uri).await?;
        assert_eq!(s, StatusCode::OK, "{uri}: {body}");
        let text = body.to_string();
        assert!(!text.contains("Synthetic note"), "{uri}: {text}");
        assert!(!text.contains("cycle"), "{uri}: {text}");
    }
    Ok(())
}
