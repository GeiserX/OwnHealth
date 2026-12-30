//! Cycle history over REST: stored periods, the history view that keeps the daily log and the
//! periods apart, the CSV import with its preview, the CSV export, and the access rule (read:records
//! and read:sensitive on one grant) on every route. All data is synthetic (`fixtures/cycle`).

use anyhow::Context;
use axum::body::Body;
use http::{Method, Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Principal, effective_permission};
use ownhealth_core::cycle_csv as csvi;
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
    // The cycle from the August period ends on August 31, before the window. The one that starts on
    // September 1 runs to the day before the September 29 period, inside the window.
    for (start, end) in [
        ("2026-09-01", "2026-09-05"),
        ("2026-08-04", "2026-08-08"),
        ("2026-09-29", "2026-10-03"),
    ] {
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
        "/profiles/alex/cycle/history?from=2026-09-01&to=2026-09-10&as_of=2026-09-29",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{h}");
    assert_eq!(
        h["coverage"],
        json!({"days": 10, "logged": 2, "in_period_only": 3, "unknown": 5})
    );
    assert_eq!(h["entries"].as_array().map(Vec::len), Some(2));
    assert_eq!(h["intervals"].as_array().map(Vec::len), Some(1));
    assert_eq!(h["period_cycles"].as_array().map(Vec::len), Some(1), "{h}");
    assert_eq!(h["period_cycles"][0]["start_on"], "2026-09-01", "{h}");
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
    let (doc_type, sensitive, kind, import_ref): (Option<String>, Option<String>, String, Option<String>) =
        sqlx::query_as(
            "select d.doc_type, d.flags->>'sensitive', s.kind, s.import_ref \
             from cycle_entry e join src s on s.id = e.src_id join document d on d.id = s.document_id \
             where e.profile_id = $1 and e.entry_date = '2026-09-01'",
        )
        .bind(a.family.profile("alex"))
        .fetch_one(&a.rt.pool)
        .await?;
    // The original is classified as cycle data: only a caller with both read scopes on one grant
    // lists, opens or moves it.
    assert_eq!(
        (doc_type.as_deref(), sensitive.as_deref()),
        (Some("cycle"), Some("true"))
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

// ------------------------------------------------------------ review round 1 ----

async fn post_as(a: &App, user: &str, uri: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
    req(a, user, Method::POST, uri, Some(body)).await
}

/// Import a file on a profile as a user: preview, then confirm.
async fn import_on(a: &App, user: &str, slug: &str, csv: &str, filename: &str) -> anyhow::Result<Value> {
    let (s, plan) = post_as(
        a,
        user,
        &format!("/profiles/{slug}/cycle/import/preview"),
        json!({"csv": csv, "filename": filename}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{plan}");
    let (s, done) = post_as(
        a,
        user,
        &format!("/profiles/{slug}/cycle/import"),
        json!({"csv": csv, "filename": filename, "fingerprint": plan["fingerprint"]}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    Ok(done)
}

/// The markers of cycle data in a response: the file's name and ID, the records' IDs, the values,
/// and the names of the cycle tables, tools and events.
fn leaks(text: &str, markers: &[String]) -> Vec<String> {
    markers.iter().filter(|m| text.contains(m.as_str())).cloned().collect()
}

async fn get_all(a: &App, user: &str, paths: &[String]) -> anyhow::Result<Vec<(String, StatusCode, String)>> {
    let mut out = Vec::new();
    for path in paths {
        let (status, bytes, _) = raw(a, user, Method::GET, path, None).await?;
        out.push((path.clone(), status, String::from_utf8_lossy(&bytes).to_string()));
    }
    Ok(out)
}

/// Every file of a profile's ZIP export, names and bodies, as one text.
async fn zip_text(a: &App, user: &str, slug: &str) -> anyhow::Result<String> {
    let (status, bytes, _) = raw(
        a,
        user,
        Method::POST,
        &format!("/profiles/{slug}/export"),
        Some(json!({"fmt": "zip"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    let mut text = String::new();
    for (name, body) in ownhealth_auth::testing::unzip(&bytes)? {
        text.push_str(&name);
        text.push('\n');
        text.push_str(&String::from_utf8_lossy(&body));
        text.push('\n');
    }
    Ok(text)
}

#[tokio::test]
async fn a_records_only_caller_sees_no_cycle_data_on_any_generic_path() -> R {
    let a = app().await?;
    let lucia = a.family.profile("lucia");
    // Alex and Sam are both Lucía's guardians. Alex imports her cycle file; Sam reads her history.
    let done = import_on(&a, "alex", "lucia", TRACKER, "synthetic-lucia-cycle.csv").await?;
    let doc = done["document_id"].as_str().context("document")?.to_string();
    let (s, _) = req(&a, "sam", Method::GET, "/profiles/lucia/cycle/history", None).await?;
    assert_eq!(s, StatusCode::OK);
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select id from cycle_entry where profile_id = $1 union all select id from cycle_interval where profile_id = $1",
    )
    .bind(lucia)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(ids.len(), 6);
    let mut markers: Vec<String> = [
        doc.as_str(),
        "synthetic-lucia-cycle",
        "Synthetic note",
        "d-0901",
        "cycle_entry",
        "cycle_interval",
        "cycle_import",
        "cycle_history",
        "\"cycle\"",
    ]
    .iter()
    .map(|m| (*m).to_string())
    .collect();
    markers.extend(ids.iter().map(Uuid::to_string));
    let paths: Vec<String> = vec![
        "/profiles/lucia/documents".into(),
        "/profiles/lucia/documents?q=synthetic".into(),
        "/profiles/lucia/documents?type=cycle".into(),
        "/profiles/lucia/documents?type=other".into(),
        "/profiles/lucia/timeline".into(),
        "/profiles/lucia/gaps".into(),
        "/profiles/lucia/status".into(),
        "/profiles/lucia/dashboard".into(),
        "/audit?profile=lucia".into(),
        "/audit/who?profile=lucia".into(),
        "/audit".into(),
        format!("/documents/{doc}"),
        format!("/documents/{doc}/file"),
    ];

    // Positive control: with both scopes the same paths show the file, the audit rows and the
    // archive's cycle tables, so the scan below can fail.
    let shown: String = get_all(&a, "sam", &paths)
        .await?
        .into_iter()
        .map(|(_, _, body)| body)
        .collect();
    assert!(shown.contains(&doc), "the list shows the file to a cycle reader");
    assert!(
        shown.contains("cycle_import"),
        "the audit log shows the import to a cycle reader"
    );
    assert!(zip_text(&a, "sam", "lucia").await?.contains("Synthetic note"));

    // Lucía's profile now locks read:sensitive: both guardians keep read:records only. Sam's own
    // earlier read of her history is among what must disappear.
    sqlx::query("update profile set locks = array['read:sensitive'] where id = $1")
        .bind(lucia)
        .execute(&a.rt.pool)
        .await?;
    // An ordinary audit row, with no resource type, IDs or arguments, stays in the log and the archive.
    let mut c = a.rt.pool.acquire().await?;
    ownhealth_core::audit::write_audit(
        &mut c,
        &ownhealth_core::audit::AuditEvent {
            actor_id: Some(a.family.user("alex")),
            tool: Some("GET /synthetic-plain-read".into()),
            profile_id: Some(lucia),
            ..ownhealth_core::audit::AuditEvent::new("user", "ui", "read")
        },
    )
    .await?;
    drop(c);
    let (_, log, _) = raw(&a, "sam", Method::GET, "/audit?profile=lucia", None).await?;
    assert!(
        String::from_utf8_lossy(&log).contains("synthetic-plain-read"),
        "the log keeps an ordinary row"
    );
    assert!(
        zip_text(&a, "sam", "lucia").await?.contains("synthetic-plain-read"),
        "the archive keeps an ordinary audit row"
    );
    for (path, status, body) in get_all(&a, "sam", &paths).await? {
        assert!(
            status.is_success() || status == StatusCode::NOT_FOUND,
            "{path}: {status} {body}"
        );
        let found = leaks(&body, &markers);
        assert!(found.is_empty(), "{path} shows {found:?}: {body}");
    }
    for path in [format!("/documents/{doc}"), format!("/documents/{doc}/file")] {
        let (s, _, _) = raw(&a, "sam", Method::GET, &path, None).await?;
        assert_eq!(s, StatusCode::NOT_FOUND, "{path}");
    }
    // Writes on the file are as unknown as reads, and change nothing.
    let (s, body) = post_as(
        &a,
        "sam",
        &format!("/documents/{doc}/retract"),
        json!({"reason": "Synthetic"}),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
    assert!(leaks(&body.to_string(), &markers).is_empty(), "{body}");
    let (s, body) = post_as(
        &a,
        "sam",
        &format!("/documents/{doc}/assign"),
        json!({"profile": "sam"}),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
    let (status, owner): (String, Uuid) = sqlx::query_as("select status, profile_id from document where id = $1::uuid")
        .bind(&doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!((status.as_str(), owner), ("active", lucia));
    // The archive keeps every other file and table and leaves the cycle data out.
    let zip = zip_text(&a, "sam", "lucia").await?;
    let found = leaks(&zip, &markers);
    assert!(found.is_empty(), "the archive shows {found:?}");
    assert!(zip.contains("manifest"), "{zip}");
    Ok(())
}

#[tokio::test]
async fn a_cycle_file_never_moves_to_another_profile() -> R {
    let a = app().await?;
    let (s, done) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc = done["document_id"].as_str().context("document")?;
    // Alex reads cycle data on both profiles and still may not move the file away from its records.
    let (s, body) = post(&a, &format!("/documents/{doc}/assign"), json!({"profile": "lucia"})).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "cycle_wrong_profile");
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1::uuid")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, a.family.profile("alex"));
    Ok(())
}

#[tokio::test]
async fn a_preview_confirmed_on_another_profile_is_stale() -> R {
    let a = app().await?;
    // Both profiles are empty, so the rows plan the same on both: only the profile tells them apart.
    let csv = "date,flow\n2026-09-02,light\n";
    let plan = preview(&a, csv).await?;
    let (s, body) = post_as(
        &a,
        "sam",
        "/profiles/sam/cycle/import",
        json!({"csv": csv, "filename": "cycle.csv", "fingerprint": plan["fingerprint"]}),
    )
    .await?;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "stale_preview", "{body}");
    let n: i64 = sqlx::query_scalar("select count(*) from cycle_entry where profile_id = $1")
        .bind(a.family.profile("sam"))
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(n, 0);
    Ok(())
}

#[tokio::test]
async fn a_start_known_to_the_month_covers_the_month() -> R {
    let a = app().await?;
    let base = "/profiles/alex/cycle/intervals";
    let (s, body) = post(&a, base, json!({"start_on": "2026-09-01", "start_precision": "month"})).await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, body) = post(&a, base, json!({"start_on": "2026-09-18", "end_on": "2026-09-20"})).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "period_overlap", "{body}");
    assert_eq!(body["detail"]["start_on"], "2026-09-01", "{body}");
    assert_eq!(body["detail"]["start_precision"], "month", "{body}");
    assert_eq!(body["detail"]["end_on"], Value::Null, "{body}");
    let (s, body) = post(&a, base, json!({"start_on": "2026-10-01", "end_on": "2026-10-03"})).await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    // The import preview uses the same rule.
    let plan = preview(&a, "start,end\n2026-09-18,2026-09-20\n").await?;
    assert_eq!(actions(&plan), vec!["conflict"]);
    Ok(())
}

/// A period written straight to the table, as another writer that skips the app's lock would.
async fn insert_interval(
    c: &mut sqlx::PgConnection,
    profile: Uuid,
    span: (&str, &str, Option<&str>),
    supersedes: Option<Uuid>,
) -> Result<Uuid, sqlx::Error> {
    let (start, precision, end) = span;
    let src = ownhealth_core::provenance::create_src(
        &mut *c,
        &ownhealth_core::provenance::SrcIn {
            profile_id: Some(profile),
            ..ownhealth_core::provenance::SrcIn::manual(None)
        },
    )
    .await
    .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    sqlx::query_scalar(
        "insert into cycle_interval (profile_id, start_on, end_on, start_precision, end_precision, classification, \
         src_id, accepted_by, supersedes, sensitivity) \
         values ($1, $2::date, $3::date, $4, case when $3::date is null then null else 'day' end, 'reported', $5, \
                 'person', $6, array['reproductive']) \
         returning id",
    )
    .bind(profile)
    .bind(start)
    .bind(end)
    .bind(precision)
    .bind(src)
    .bind(supersedes)
    .fetch_one(&mut *c)
    .await
}

fn sqlstate(e: &sqlx::Error) -> Option<String> {
    match e {
        sqlx::Error::Database(db) => db.code().map(|c| c.to_string()),
        _ => None,
    }
}

#[tokio::test]
async fn the_database_refuses_overlapping_current_periods_from_concurrent_writers() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    // Two writers that never take the app's lock, each in its own transaction on its own connection.
    let mut one = a.rt.pool.begin().await?;
    let two = a.rt.pool.begin().await?;
    insert_interval(&mut one, alex, ("2026-09-01", "month", None), None).await?;
    let second = tokio::spawn(async move {
        let mut two = two;
        let r = insert_interval(&mut two, alex, ("2026-09-18", "day", Some("2026-09-20")), None).await;
        (r, two)
    });
    // the first commits only once the second waits on it (the exclusion check), so the test reaches
    // the race it names on every run
    let mut waiting = false;
    for _ in 0..200 {
        waiting = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and query like 'insert into cycle_interval%')",
        )
        .fetch_one(&a.rt.pool)
        .await?;
        if waiting {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(waiting, "the second writer never waited on the first");
    one.commit().await?;
    let (second, two) = second.await?;
    let err = second.expect_err("the second writer overlaps the first");
    assert_eq!(sqlstate(&err).as_deref(), Some("23P01"), "{err}");
    two.rollback().await?;
    // A period after the month is fine.
    let mut c = a.rt.pool.acquire().await?;
    insert_interval(&mut c, alex, ("2026-10-01", "day", Some("2026-10-02")), None).await?;
    Ok(())
}

// A period ID of another profile is "not found" at once: the lock names the caller's profile, so it
// never waits for that profile's writer.
#[tokio::test]
async fn a_period_of_another_profile_is_not_found_without_waiting_for_its_writer() -> R {
    let a = app().await?;
    let (alex, sam) = (a.family.profile("alex"), a.family.profile("sam"));
    let mut c = a.rt.pool.acquire().await?;
    let theirs = insert_interval(&mut c, sam, ("2026-09-01", "day", Some("2026-09-03")), None).await?;
    let mut writer = a.rt.pool.begin().await?;
    sqlx::query("select id from cycle_interval where id = $1 for update")
        .bind(theirs)
        .execute(&mut *writer)
        .await?;
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("set local lock_timeout = '500ms'")
        .execute(&mut *tx)
        .await?;
    let perm = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let err = ownhealth_core::cycle_history::retract_interval(&mut tx, &perm, theirs, "Synthetic")
        .await
        .expect_err("another profile's period");
    assert!(matches!(err, ownhealth_core::Error::NotFound(_)), "{err:?}");
    tx.rollback().await?;
    writer.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn a_version_chain_stays_on_one_profile_with_one_current_version() -> R {
    let a = app().await?;
    let (alex, sam) = (a.family.profile("alex"), a.family.profile("sam"));
    let mut c = a.rt.pool.acquire().await?;
    let first = insert_interval(&mut c, alex, ("2026-05-01", "day", Some("2026-05-04")), None).await?;
    // Another profile's version cannot continue Alex's chain.
    let err = insert_interval(&mut c, sam, ("2026-05-01", "day", Some("2026-05-05")), Some(first))
        .await
        .expect_err("cross-profile successor");
    assert!(matches!(sqlstate(&err).as_deref(), Some("23503" | "23514")), "{err}");
    // A successor while its predecessor is still current would make two current versions.
    let err = insert_interval(&mut c, alex, ("2026-06-01", "day", Some("2026-06-02")), Some(first))
        .await
        .expect_err("predecessor still current");
    assert_eq!(sqlstate(&err).as_deref(), Some("23514"), "{err}");
    // The app's correction (supersede, then insert) still works.
    let (s, body) = post(
        &a,
        &format!("/profiles/alex/cycle/intervals/{first}/correct"),
        json!({"start_on": "2026-05-01", "end_on": "2026-05-05", "reason": "Synthetic correction"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    Ok(())
}

#[tokio::test]
async fn an_item_that_moved_to_another_date_corrects_its_day() -> R {
    let a = app().await?;
    let (s, _) = import(&a, "date,flow,item_id\n2026-09-02,light,day-7\n", json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    let moved = "date,flow,item_id\n2026-09-03,light,day-7\n";
    let plan = preview(&a, moved).await?;
    assert_eq!(actions(&plan), vec!["conflict"], "{plan}");
    assert_eq!(plan["rows"][0]["existing"]["date"], "2026-09-02");
    let (s, done) = import(&a, moved, json!({"2": "replace"}), Some("The tracker moved it")).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let days: Vec<chrono::NaiveDate> =
        sqlx::query_scalar("select entry_date from cycle_entry where profile_id = $1 and status = 'current'")
            .bind(a.family.profile("alex"))
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(days, vec![chrono::NaiveDate::from_ymd_opt(2026, 9, 3).context("date")?]);
    // The corrected day still answers to the item.
    let again = preview(&a, moved).await?;
    assert_eq!(actions(&again), vec!["unchanged"]);
    Ok(())
}

// A moved item whose new date holds another day is refused, and the preview shows the item's stored
// day: the preview's audit row names that day too.
#[tokio::test]
async fn a_moved_item_on_a_taken_date_audits_the_day_it_shows() -> R {
    let a = app().await?;
    let (s, _) = import(
        &a,
        "date,flow,item_id\n2026-09-02,light,day-7\n2026-09-03,heavy,day-8\n",
        json!({}),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED);
    let plan = preview(&a, "date,flow,item_id\n2026-09-03,light,day-7\n").await?;
    assert_eq!(actions(&plan), vec!["invalid"], "{plan}");
    assert_eq!(plan["rows"][0]["problems"][0]["code"], "item_date_taken", "{plan}");
    assert_eq!(plan["rows"][0]["existing"]["date"], "2026-09-02", "{plan}");
    let shown: Uuid = sqlx::query_scalar(
        "select id from cycle_entry where profile_id = $1 and entry_date = '2026-09-02' and status = 'current'",
    )
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    let taken: Uuid = sqlx::query_scalar(
        "select id from cycle_entry where profile_id = $1 and entry_date = '2026-09-03' and status = 'current'",
    )
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    let audited: Vec<String> = sqlx::query_scalar(
        "select coalesce(resource_ids, '{}') from audit_event where resource_type = 'cycle_import' \
         and action = 'read' order by id desc limit 1",
    )
    .fetch_one(&a.rt.pool)
    .await?;
    let mut expected = vec![shown.to_string(), taken.to_string()];
    expected.sort();
    assert_eq!(audited, expected);
    Ok(())
}

// A confirmation that writes still read the stored day it compared a row with: its audit names it,
// as the audit of a confirmation that writes nothing does.
#[tokio::test]
async fn a_confirmation_that_writes_audits_the_day_it_compared() -> R {
    let a = app().await?;
    let (s, _) = import(&a, "date,flow\n2026-09-02,light\n", json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    let stored: Uuid = sqlx::query_scalar(
        "select id from cycle_entry where profile_id = $1 and entry_date = '2026-09-02' and status = 'current'",
    )
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    // a differing row kept as stored, and a new day that is written
    let csv = "date,flow\n2026-09-02,heavy\n2026-09-05,light\n";
    let (s, done) = import(&a, csv, json!({"2": "keep"}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let audited: Vec<Vec<String>> = sqlx::query_scalar(
        "select coalesce(resource_ids, '{}') from audit_event where resource_type = 'cycle_import' \
         and action = 'read' order by id",
    )
    .fetch_all(&a.rt.pool)
    .await?;
    // the preview's read, then the confirmation's
    let naming = audited.iter().filter(|ids| *ids == &vec![stored.to_string()]).count();
    assert_eq!(naming, 2, "{audited:?}");
    Ok(())
}

// A period row that overlaps several stored periods is refused, and the preview says how many: a
// stored period added since the preview changes what the person saw, so the fingerprint changes too.
#[tokio::test]
async fn the_fingerprint_follows_the_stored_periods_a_row_was_compared_with() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut c = a.rt.pool.acquire().await?;
    insert_interval(&mut c, alex, ("2026-09-01", "day", Some("2026-09-03")), None).await?;
    insert_interval(&mut c, alex, ("2026-09-06", "day", Some("2026-09-08")), None).await?;
    let csv = "record,start,end\nperiod,2026-09-01,2026-09-20\n";
    let before = preview(&a, csv).await?;
    assert_eq!(actions(&before), vec!["invalid"], "{before}");
    insert_interval(&mut c, alex, ("2026-09-12", "day", Some("2026-09-14")), None).await?;
    let after = preview(&a, csv).await?;
    assert_eq!(actions(&after), vec!["invalid"], "{after}");
    assert_ne!(before["fingerprint"], after["fingerprint"]);
    // control: nothing changed, the same fingerprint
    assert_eq!(preview(&a, csv).await?["fingerprint"], after["fingerprint"]);
    Ok(())
}

#[tokio::test]
async fn a_confirmation_rechecks_each_planned_version_under_a_lock() -> R {
    let a = app().await?;
    let (s, _) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    let csv = "date,flow,pain,symptoms\n2026-09-02,medium,4,cramps\n";
    let mut c = a.rt.pool.acquire().await?;
    let perm = effective_permission(
        &mut c,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        a.family.profile("alex"),
    )
    .await?;
    let parsed = csvi::parse_csv(csv.as_bytes())?;
    let plan = csvi::plan_import(&mut c, &perm, &parsed).await?;
    assert_eq!(plan.rows[0].action, csvi::Action::Corroborate);
    // A manual correction lands between the plan and the writes.
    let id = plan.rows[0].existing_id.context("planned record")?;
    let (s, body) = post(
        &a,
        &format!("/profiles/alex/cycle/{id}/correct"),
        json!({"date": "2026-09-02", "flow": "heavy", "pain": null, "symptoms": [], "note": null, "reason": "Synthetic"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let mut tx = a.rt.pool.begin().await?;
    let doc: Uuid = sqlx::query_scalar("select id from document where profile_id = $1 limit 1")
        .bind(a.family.profile("alex"))
        .fetch_one(&mut *tx)
        .await?;
    let source = csvi::ImportSource {
        user_id: Some(a.family.user("alex")),
        document_id: doc,
        reason: "import",
    };
    let err = csvi::commit_import(&mut tx, &perm, &parsed, &plan, &Default::default(), &source)
        .await
        .expect_err("the planned version is gone");
    assert_eq!(err.coded_code(), Some("stale_preview"), "{err}");
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn one_stored_period_takes_one_replacement() -> R {
    let a = app().await?;
    let (s, body) = post(
        &a,
        "/profiles/alex/cycle/intervals",
        json!({"start_on": "2026-09-01", "end_on": "2026-09-30", "start_precision": "month", "end_precision": "month"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let csv = "start,end\n2026-09-02,2026-09-04\n2026-09-20,2026-09-22\n";
    let plan = preview(&a, csv).await?;
    assert_eq!(actions(&plan), vec!["conflict", "conflict"]);
    assert_eq!(plan["rows"][0]["same_record"], json!([3]), "{plan}");
    let (s, body) = import(&a, csv, json!({"2": "replace", "3": "replace"}), Some("Synthetic")).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"]["code"], "one_replacement", "{body}");
    assert_eq!(body["detail"]["lines"], json!([2, 3]), "{body}");
    let (s, done) = import(&a, csv, json!({"2": "replace", "3": "keep"}), Some("Synthetic")).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    assert_eq!(done["outcome"]["periods_replaced"], 1);
    Ok(())
}

#[tokio::test]
async fn the_largest_file_previews_within_a_bounded_answer() -> R {
    let a = app().await?;
    let mut csv = String::from("start,end\n");
    for _ in 0..csvi::CSV_MAX_ROWS {
        csv.push_str("2026-09-01,2026-09-05\n");
    }
    let (s, bytes, _) = raw(
        &a,
        "alex",
        Method::POST,
        "/profiles/alex/cycle/import/preview",
        Some(json!({"csv": csv})),
    )
    .await?;
    assert_eq!(s, StatusCode::OK);
    let plan: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(plan["rows"].as_array().map(Vec::len), Some(csvi::CSV_MAX_ROWS));
    // Each row names at most five other lines and a count: the answer grows with the rows, not with
    // their pairs (all 5,000 overlap each other here).
    assert!(bytes.len() < 4 * 1024 * 1024, "{} bytes", bytes.len());
    let message = plan["rows"][0]["problems"][0]["message"].as_str().unwrap_or_default();
    assert!(
        message.ends_with(&format!("and {} more.", csvi::CSV_MAX_ROWS - 1 - csvi::LINES_SHOWN)),
        "{message}"
    );
    Ok(())
}

#[tokio::test]
async fn retracting_a_file_takes_its_corroboration_with_it() -> R {
    let a = app().await?;
    let (s, body) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-09-02", "flow": "medium", "pain": null, "symptoms": [], "note": null}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let csv = "date,flow\n2026-09-02,medium\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    assert_eq!(done["outcome"]["linked"], 1);
    let corroborated = |h: &Value| {
        h["corroboration"]["entries"]
            .as_object()
            .is_some_and(|m| m.values().any(|v| v.as_array().is_some_and(|a| !a.is_empty())))
    };
    let history = "/profiles/alex/cycle/history?from=2026-09-01&to=2026-09-30&as_of=2026-10-01";
    let (_, h) = get(&a, history).await?;
    assert!(corroborated(&h), "{h}");
    let doc = done["document_id"].as_str().context("document")?;
    let (s, body) = post(
        &a,
        &format!("/documents/{doc}/retract"),
        json!({"reason": "Wrong file"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let (_, h) = get(&a, history).await?;
    assert!(!corroborated(&h), "the retracted file still corroborates: {h}");
    assert_eq!(h["entries"].as_array().map(Vec::len), Some(1), "the day stays: {h}");
    // The same file again is not "already imported": it would link again.
    let again = preview(&a, csv).await?;
    assert_eq!(actions(&again), vec!["corroborate"]);
    Ok(())
}

#[tokio::test]
async fn malformed_rows_are_flagged_and_whole_columns_may_be_left_out() -> R {
    let a = app().await?;
    let plan = preview(
        &a,
        "date,flow,note\n2026-09-02,light,first part, second part\n2026-09-03,light,\"ok\" extra\n2026-09-04,light\n",
    )
    .await?;
    let codes: Vec<Vec<String>> = plan["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            r["problems"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| p["code"].as_str().unwrap_or_default().to_string())
                .collect()
        })
        .collect();
    assert_eq!(codes[0], vec!["extra_cells"], "{plan}");
    assert_eq!(codes[1], vec!["bad_quotes"], "{plan}");
    assert!(codes[2].is_empty(), "a short row leaves its last cells empty: {plan}");
    assert_eq!(actions(&plan), vec!["invalid", "invalid", "new"]);
    let (s, body) = post(
        &a,
        "/profiles/alex/cycle/import/preview",
        json!({"csv": "date,note\n2026-09-02,\"never closed\n"}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"]["code"], "csv_unclosed_quote", "{body}");
    assert_eq!(body["detail"]["line"], 2, "{body}");
    let (s, body) = post(&a, "/profiles/alex/cycle/import/preview", json!({"csv": ""})).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"]["code"], "csv_empty", "{body}");
    Ok(())
}

#[tokio::test]
async fn an_export_past_the_import_limits_splits_into_parts_that_import_back() -> R {
    let a = app().await?;
    // CSV_MAX_ROWS + 1 days, written straight to the table (an import would need two files).
    let alex = a.family.profile("alex");
    let mut c = a.rt.pool.acquire().await?;
    let src = ownhealth_core::provenance::create_src(
        &mut c,
        &ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        },
    )
    .await?;
    sqlx::query(
        "insert into cycle_entry (profile_id, entry_date, flow, note, src_id, accepted_by, sensitivity) \
         select $1, date '2000-01-01' + n, 'light', case when n = 0 then $4 end, $2, 'person', array['reproductive'] \
         from generate_series(0, $3) n",
    )
    .bind(alex)
    .bind(&src)
    .bind(i32::try_from(csvi::CSV_MAX_ROWS)?)
    .bind("'=literal")
    .execute(&mut *c)
    .await?;
    drop(c);
    let (s, bytes, kind) = raw(&a, "alex", Method::GET, "/profiles/alex/cycle/export", None).await?;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(kind, "application/zip");
    let parts = ownhealth_auth::testing::unzip(&bytes)?;
    assert_eq!(
        parts.keys().cloned().collect::<Vec<_>>(),
        vec!["cycle-1.csv".to_string(), "cycle-2.csv".to_string()]
    );
    let mut rows = 0;
    for body in parts.values() {
        let text = std::str::from_utf8(body)?;
        let plan = preview(&a, text).await?;
        rows += plan["rows"].as_array().map_or(0, Vec::len);
        assert!(
            actions(&plan).iter().all(|x| x == "unchanged"),
            "a part reads back unchanged"
        );
    }
    assert_eq!(rows, csvi::CSV_MAX_ROWS + 1);
    // A note that starts with an apostrophe and a formula sign gets one more apostrophe, and reads
    // back as it was stored (the preview above found it unchanged).
    let first = std::str::from_utf8(&parts["cycle-1.csv"])?;
    assert!(first.contains(",''=literal,"), "{}", &first[..400.min(first.len())]);
    Ok(())
}

// ---------------------------------------------------------------------- MCP ----

/// A token of `user` on `profiles` with every scope except `without`.
async fn token(
    a: &App,
    user: &str,
    profiles: &[&str],
    without: &[&str],
    identity_mode: &str,
) -> anyhow::Result<String> {
    let mut c = a.rt.pool.acquire().await?;
    let scopes: Vec<String> = ownhealth_core::access::all_scopes()
        .into_iter()
        .filter(|s| !without.contains(&s.as_str()))
        .collect();
    let tok = ownhealth_auth::tokens::create_token(
        &mut c,
        &ownhealth_auth::tokens::TokenIn {
            user_id: a.family.user(user),
            label: "Claude Code · test",
            profile_ids: profiles.iter().map(|p| a.family.profile(p)).collect(),
            scopes,
            default_profile: None,
            days: 30,
            identity_mode,
            lang: "en",
            units: "si",
        },
    )
    .await?;
    Ok(tok.plaintext)
}

/// One MCP request (`tools/call` or `resources/read`); the JSON-RPC result.
async fn mcp(a: &App, token: &str, method: &str, params: Value) -> anyhow::Result<Value> {
    let name = params
        .get("name")
        .or_else(|| params.get("uri"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut params = params;
    params["_meta"] = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                             "io.modelcontextprotocol/clientCapabilities": {}});
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", method)
        .header("mcp-name", &name)
        .body(Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let v: Value = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(
        v.get("error").is_none(),
        "MCP JSON-RPC error for {method} ({name}): {}",
        v["error"]
    );
    let result = v
        .get("result")
        .filter(|r| r.is_object())
        .with_context(|| format!("MCP response for {method} ({name}) missing result object: {v}"))?;
    Ok(result.clone())
}

async fn tool(a: &App, token: &str, name: &str, args: Value) -> anyhow::Result<Value> {
    mcp(a, token, "tools/call", json!({"name": name, "arguments": args})).await
}

fn tool_error(result: &Value) -> Option<String> {
    (result["isError"] == json!(true)).then(|| result["structuredContent"]["code"].as_str().unwrap_or("?").to_string())
}

#[tokio::test]
async fn mcp_cycle_tools_and_proposals_need_both_read_scopes_on_one_grant() -> R {
    let a = app().await?;
    let (s, _) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    // Authorized control: the tools answer.
    for name in ["list_cycle_entries", "get_cycle_history"] {
        let r = tool(
            &a,
            &full,
            name,
            json!({"profile": "alex", "from": "2026-08-01", "to": "2026-09-30"}),
        )
        .await?;
        assert_eq!(tool_error(&r), None, "{name}: {r}");
    }
    // A token missing either scope gets the scope error on every cycle tool and proposal kind.
    for missing in ["read:sensitive", "read:records"] {
        let tok = token(&a, "alex", &["alex"], &[missing], "full").await?;
        for name in ["list_cycle_entries", "get_cycle_history"] {
            let r = tool(&a, &tok, name, json!({"profile": "alex"})).await?;
            assert_eq!(
                tool_error(&r).as_deref(),
                Some("scope_missing"),
                "{missing} {name}: {r}"
            );
            assert!(!r.to_string().contains("Synthetic note"), "{r}");
        }
        for kind in ["cycle_entry", "cycle_interval"] {
            let fields = if kind == "cycle_entry" {
                json!({"date": "2026-10-01", "flow": "light"})
            } else {
                json!({"start_on": "2026-10-01"})
            };
            let r = tool(
                &a,
                &tok,
                "propose_change",
                json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind, "op": "add",
                       "reason": "Synthetic", "fields": fields}),
            )
            .await?;
            assert_eq!(
                tool_error(&r).as_deref(),
                Some("scope_missing"),
                "{missing} {kind}: {r}"
            );
        }
    }
    // Positive control: the same two proposal kinds succeed with a full-scope token and fresh request ids.
    for (kind, fields) in [
        ("cycle_entry", json!({"date": "2026-10-01", "flow": "light"})),
        ("cycle_interval", json!({"start_on": "2026-10-01"})),
    ] {
        let r = tool(
            &a,
            &full,
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind, "op": "add",
                   "reason": "Synthetic", "fields": fields}),
        )
        .await?;
        assert_eq!(tool_error(&r), None, "full-scope {kind}: {r}");
    }
    // A malformed proposal names its field path and the range the schema allows.
    let r = tool(
        &a,
        &full,
        "propose_change",
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "cycle_entry", "op": "add",
               "reason": "Synthetic", "fields": {"date": "2026-10-01", "pain": 11}}),
    )
    .await?;
    assert_eq!(tool_error(&r).as_deref(), Some("bad_input"), "{r}");
    assert_eq!(r["structuredContent"]["field"], "fields.pain", "{r}");
    // A day the writer refuses is refused before it is queued, never after a review.
    let queued = count(
        &a,
        "select count(*) from review_item where profile_id = $1 and kind = 'mcp_change'",
    )
    .await?;
    for date in ["0000-12-31", "10000-01-01"] {
        let r = tool(
            &a,
            &full,
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "cycle_entry", "op": "add",
                   "reason": "Synthetic", "fields": {"date": date, "flow": "light"}}),
        )
        .await?;
        assert_eq!(tool_error(&r).as_deref(), Some("bad_input"), "{date}: {r}");
        assert_eq!(r["structuredContent"]["field"], "fields.date", "{date}: {r}");
    }
    assert_eq!(
        count(
            &a,
            "select count(*) from review_item where profile_id = $1 and kind = 'mcp_change'"
        )
        .await?,
        queued
    );
    assert!(
        r["structuredContent"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("10"),
        "{r}"
    );
    Ok(())
}

#[tokio::test]
async fn an_mcp_period_change_shows_every_field_approval_stores_and_only_cycle_readers_review_it() -> R {
    let a = app().await?;
    let (s, period) = post(
        &a,
        "/profiles/alex/cycle/intervals",
        // known to the month, with no end yet: a first end is known to the day
        json!({"start_on": "2025-11-01", "start_precision": "month"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{period}");
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let h = tool(
        &a,
        &full,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2025-11-01", "to": "2025-11-30"}),
    )
    .await?;
    let row = &h["structuredContent"]["data"]["periods"][0];
    let target = json!({"id": row["id"], "version": row["version"]});
    let r = tool(
        &a,
        &full,
        "propose_change",
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "cycle_interval", "op": "correct",
               "target": target, "reason": "Synthetic", "fields": {"end_on": "2025-11-20"}}),
    )
    .await?;
    assert_eq!(tool_error(&r), None, "{r}");
    let proposal = r["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("proposal")?
        .to_string();
    let payload: Value = sqlx::query_scalar("select payload from review_item where id = $1::uuid")
        .bind(&proposal)
        .fetch_one(&a.rt.pool)
        .await?;
    // Approval also changes the end's precision to the day: the card must show it.
    assert_eq!(payload["next_fields"], json!({"end_precision": "day"}), "{payload}");
    assert_eq!(payload["previous_fields"]["end_precision"], Value::Null, "{payload}");
    assert_eq!(payload["previous_fields"]["end_on"], Value::Null, "{payload}");
    assert_eq!(payload["sensitive"], true, "{payload}");

    // Sam reviews Alex's queue with read:records only: no list row, no count, no detail, no approval.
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
    let (s, list) = req(&a, "sam", Method::GET, "/review?profile=alex", None).await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert!(!list.to_string().contains(&proposal), "{list}");
    assert_eq!(list["open_by_kind"].get("mcp_change"), None, "{list}");
    let (s, body) = req(&a, "sam", Method::GET, &format!("/review/{proposal}"), None).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
    let (s, body) = post_as(&a, "sam", &format!("/review/{proposal}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
    // Authorized control: Alex sees, counts and approves it, and the stored period is what the card said.
    let (s, list) = req(&a, "alex", Method::GET, "/review?profile=alex", None).await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert!(list.to_string().contains(&proposal), "{list}");
    let (s, body) = post(&a, &format!("/review/{proposal}/accept"), json!({})).await?;
    assert!(s.is_success(), "{s} {body}");
    let (end, precision): (chrono::NaiveDate, Option<String>) =
        sqlx::query_as("select end_on, end_precision from cycle_interval where profile_id = $1 and status = 'current'")
            .bind(a.family.profile("alex"))
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(
        (end.to_string(), precision.as_deref()),
        ("2025-11-20".to_string(), Some("day"))
    );
    Ok(())
}

#[tokio::test]
async fn mcp_history_derives_nothing_from_a_hidden_period_and_names_days_by_handle() -> R {
    let a = app().await?;
    let (s, _) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    // A period whose source document sits on another profile: the source gate hides it.
    let alex = a.family.profile("alex");
    let mut c = a.rt.pool.acquire().await?;
    let sha = "ab".repeat(32);
    let doc = ownhealth_core::documents::create_document(
        &mut c,
        &ownhealth_core::documents::NewDocument::upload(
            a.family.household_id,
            Some(a.family.profile("sam")),
            &sha,
            "application/pdf",
            10,
        ),
    )
    .await?;
    let src = ownhealth_core::provenance::create_src(
        &mut c,
        &ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(doc.id),
            ..ownhealth_core::provenance::SrcIn::manual(None)
        },
    )
    .await?;
    let hidden: Uuid = sqlx::query_scalar(
        "insert into cycle_interval (profile_id, start_on, end_on, start_precision, end_precision, classification, \
         src_id, accepted_by, sensitivity) \
         values ($1, '2026-07-06', '2026-07-09', 'day', 'day', 'recorded', $2, 'person', array['reproductive']) returning id",
    )
    .bind(alex)
    .bind(&src)
    .fetch_one(&mut *c)
    .await?;
    drop(c);
    let tok = token(&a, "alex", &["alex"], &[], "pseudonymous").await?;
    let r = tool(
        &a,
        &tok,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2026-07-01", "to": "2026-09-30", "limit": 1}),
    )
    .await?;
    assert_eq!(tool_error(&r), None, "{r}");
    let data = &r["structuredContent"]["data"];
    let text = data.to_string();
    // The hidden July period adds no shown day, no cycle and no start: only August 4-8 and
    // September 4 (the 1st to 3rd are logged) are days in a period with no entry.
    assert!(!text.contains("2026-07-06"), "{text}");
    assert_eq!(data["coverage"]["in_period_only"], 6, "{text}");
    // Daily records are named by the token's handles, never by stored IDs.
    let ids: Vec<Uuid> = sqlx::query_scalar("select id from cycle_entry where profile_id = $1")
        .bind(alex)
        .fetch_all(&a.rt.pool)
        .await?;
    assert!(
        data["logged_cycles"].as_array().is_some_and(|c| !c.is_empty()),
        "{text}"
    );
    for id in ids.iter().chain(std::iter::once(&hidden)) {
        assert!(!text.contains(&id.to_string()), "{id} in {text}");
    }
    // The next page uses the same cutoff and the same gate: it must exist (two periods are visible
    // and the page holds one), take the same filters, and hold the other visible period.
    assert_eq!(data["periods"].as_array().map(Vec::len), Some(1), "{text}");
    let cursor = r["structuredContent"]["next_cursor"]
        .as_str()
        .context("a second page")?;
    let next = tool(
        &a,
        &tok,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2026-07-01", "to": "2026-09-30", "limit": 1, "cursor": cursor}),
    )
    .await?;
    assert_eq!(tool_error(&next), None, "{next}");
    let page = &next["structuredContent"]["data"]["periods"];
    assert_eq!(page.as_array().map(Vec::len), Some(1), "{next}");
    assert_ne!(page[0]["id"], data["periods"][0]["id"], "{next}");
    let starts =
        [&data["periods"][0], &page[0]].map(|p| p["fields"]["start_on"].as_str().unwrap_or_default().to_string());
    let mut starts = starts.to_vec();
    starts.sort();
    assert_eq!(starts, ["2026-08-04", "2026-09-01"], "{next}");
    assert!(!next.to_string().contains("2026-07-06"), "{next}");
    Ok(())
}

#[tokio::test]
async fn a_records_only_guardian_reads_no_cycle_event_in_the_mcp_access_log() -> R {
    let a = app().await?;
    import_on(&a, "alex", "lucia", TRACKER, "synthetic-lucia-cycle.csv").await?;
    let full = token(&a, "sam", &["lucia"], &[], "full").await?;
    let r = tool(&a, &full, "get_cycle_history", json!({"profile": "lucia"})).await?;
    assert_eq!(tool_error(&r), None, "{r}");
    // a read of no cycle data, which every reader of the log keeps seeing
    let seeded = tool(&a, &full, "list_documents", json!({"profile": "lucia"})).await?;
    assert_eq!(tool_error(&seeded), None, "{seeded}");
    let uri = "ownhealth://profile/lucia/access-log";
    let before = mcp(&a, &full, "resources/read", json!({"uri": uri})).await?.to_string();
    assert!(
        before.contains("cycle"),
        "a cycle reader sees the cycle events: {before}"
    );
    sqlx::query("update profile set locks = array['read:sensitive'] where id = $1")
        .bind(a.family.profile("lucia"))
        .execute(&a.rt.pool)
        .await?;
    let records_only = token(&a, "sam", &["lucia"], &["read:sensitive"], "full").await?;
    for tok in [&full, &records_only] {
        // The read succeeds and returns the log: a refusal has no contents, and would hide no cycle
        // event by itself.
        let log = mcp(&a, tok, "resources/read", json!({"uri": uri})).await?;
        assert_eq!(log["contents"][0]["uri"], uri, "{log}");
        let log = log.to_string();
        assert!(log.contains("list_documents"), "{log}");
        assert!(!log.contains("cycle"), "{log}");
        let docs = tool(&a, tok, "list_documents", json!({"profile": "lucia"}))
            .await?
            .to_string();
        assert!(!docs.contains("synthetic-lucia-cycle"), "{docs}");
    }
    Ok(())
}

#[tokio::test]
async fn csv_review_retracting_replacements_requires_a_correction_first() -> R {
    for (original, changed, date) in [
        (
            "date,flow\n2024-03-02,light",
            "date,flow\n2024-03-02,heavy",
            "2024-03-02",
        ),
        (
            "start,end\n2024-03-01,2024-03-05",
            "start,end\n2024-03-01,2024-03-06",
            "2024-03-01",
        ),
    ] {
        let a = app().await?;
        assert_eq!(import(&a, original, json!({}), None).await?.0, StatusCode::CREATED);
        let (s, done) = import(&a, changed, json!({"2": "replace"}), Some("New export")).await?;
        assert_eq!(s, StatusCode::CREATED, "{done}");
        let doc = done["document_id"].as_str().context("document")?;
        let (s, body) = post(
            &a,
            &format!("/documents/{doc}/retract"),
            json!({"reason": "Wrong file"}),
        )
        .await?;
        assert_eq!(s, StatusCode::CONFLICT, "{body}");
        assert!(
            body.to_string().contains(date) && body.to_string().contains("Cycle"),
            "{body}"
        );
        assert_eq!(actions(&preview(&a, changed).await?), ["unchanged"]);
        let previous = preview(&a, original).await?;
        assert_eq!(actions(&previous), ["conflict"]);
        // Correcting the replacement creates a third version. The file can then leave.
        let id = previous["rows"][0]["existing"]["id"].as_str().context("replacement")?;
        let (path, change) = if original.starts_with("date") {
            ("cycle", json!({"date": date, "flow":"light", "reason":"Restore day"}))
        } else {
            (
                "cycle/intervals",
                json!({"start_on": date, "end_on":"2024-03-05", "reason":"Restore period"}),
            )
        };
        let (s, body) = post(&a, &format!("/profiles/alex/{path}/{id}/correct"), change).await?;
        assert_eq!(s, StatusCode::CREATED, "{body}");
        let (s, body) = post(
            &a,
            &format!("/documents/{doc}/retract"),
            json!({"reason": "Wrong file"}),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(actions(&preview(&a, original).await?), ["unchanged"]);
    }
    Ok(())
}

#[tokio::test]
async fn csv_review_records_survive_until_the_last_confirming_file_is_retracted() -> R {
    let a = app().await?;
    let csv = "date,flow,start,end\n2024-03-02,light,,\n,,2024-03-01,2024-03-05\n";
    let (_, first) = import(&a, csv, json!({}), None).await?;
    let (_, second) = import(&a, &csv.replace(',', ";"), json!({}), None).await?;
    assert_eq!(second["outcome"]["linked"], 2);
    for (done, expected) in [(first, "corroborate"), (second, "new")] {
        let doc = done["document_id"].as_str().context("document")?;
        let (s, body) = post(
            &a,
            &format!("/documents/{doc}/retract"),
            json!({"reason": "Wrong file"}),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(actions(&preview(&a, csv).await?), [expected; 2]);
    }
    Ok(())
}

#[tokio::test]
async fn csv_review_cr_lines_keep_their_values_and_choices() -> R {
    let a = app().await?;
    let csv = "date,flow,note\r2024-03-01,light,\"first\"\r2024-03-02,heavy,second\r";
    let plan = preview(&a, csv).await?;
    assert_eq!(plan["rows"][0]["line"], 2);
    assert_eq!(plan["rows"][1]["line"], 3);
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    assert_eq!(actions(&preview(&a, csv).await?), ["unchanged"; 2]);
    let changed = csv.replace("light", "medium").replace("heavy", "light");
    let (s, done) = import(&a, &changed, json!({"2":"keep", "3":"replace"}), Some("Updated")).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    assert_eq!(actions(&preview(&a, &changed).await?), ["conflict", "unchanged"]);
    Ok(())
}

#[tokio::test]
async fn csv_review_unicode_spaces_do_not_change_notes_on_reimport() -> R {
    let a = app().await?;
    let csv = "date,flow,note\n2024-03-02,light,\"tired\u{a0}\"\n2024-03-03,light,\"\u{2003}\"\n";
    assert_eq!(import(&a, csv, json!({}), None).await?.0, StatusCode::CREATED);
    assert_eq!(actions(&preview(&a, csv).await?), ["unchanged"; 2]);
    Ok(())
}

#[tokio::test]
async fn csv_review_old_exports_follow_moved_and_retracted_versions() -> R {
    let a = app().await?;
    let base = "/profiles/alex/cycle";
    let (_, day) = post(&a, base, json!({"date":"2024-03-02", "flow":"light"})).await?;
    let (_, period) = post(&a, &format!("{base}/intervals"), json!({"start_on":"2024-03-01"})).await?;
    let (_, bytes, _) = raw(&a, "alex", Method::GET, &format!("{base}/export"), None).await?;
    let csv = String::from_utf8(bytes)?;
    let mut moved = Vec::new();
    for (path, record, change) in [
        (
            base,
            day,
            json!({"date":"2024-04-02", "flow":"light", "reason":"Moved"}),
        ),
        (
            "/profiles/alex/cycle/intervals",
            period,
            json!({"start_on":"2024-04-01", "reason":"Moved"}),
        ),
    ] {
        let id = record["id"].as_str().context("record")?;
        let (s, corrected) = post(&a, &format!("{path}/{id}/correct"), change).await?;
        assert_eq!(s, StatusCode::CREATED, "{corrected}");
        let next = corrected["id"].as_str().context("new id")?;
        moved.push(format!("{path}/{next}/retract"));
    }
    assert_eq!(actions(&preview(&a, &csv).await?), ["conflict"; 2]);
    for uri in moved {
        assert_eq!(post(&a, &uri, json!({"reason":"Duplicate"})).await?.0, StatusCode::OK);
    }
    let plan = preview(&a, &csv).await?;
    assert_eq!(actions(&plan), ["invalid"; 2]);
    assert_eq!(plan["rows"][0]["problems"][0]["code"], "item_retracted");
    assert_eq!(import(&a, &csv, json!({}), None).await?.0, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn csv_review_open_periods_cover_the_whole_start_month_or_year() -> R {
    let a = app().await?;
    let base = "/profiles/alex/cycle/intervals";
    for (start, precision, last, after) in [
        ("2026-09-01", "month", "2026-09-30", "2026-10-01"),
        ("2025-01-01", "year", "2025-12-31", "2026-01-01"),
    ] {
        let (s, item) = post(&a, base, json!({"start_on": start, "start_precision": precision})).await?;
        assert_eq!(s, StatusCode::CREATED, "{item}");
        let (_, list) = get(&a, &format!("{base}?from={last}&to={last}")).await?;
        assert_eq!(list["items"][0]["id"], item["id"], "{list}");
        let (_, list) = get(&a, &format!("{base}?from={after}&to={after}")).await?;
        assert_eq!(list["items"], json!([]));
    }
    Ok(())
}

// ---------------------------------------------------------------- review round 3 ----

async fn audit_rows(a: &App, rtype: &str, action: &str) -> anyhow::Result<Vec<Vec<String>>> {
    Ok(sqlx::query_scalar(
        "select coalesce(resource_ids, '{}') from audit_event where profile_id = $1 and resource_type = $2 \
         and action = $3 order by id",
    )
    .bind(a.family.profile("alex"))
    .bind(rtype)
    .bind(action)
    .fetch_all(&a.rt.pool)
    .await?)
}

#[tokio::test]
async fn cr3_a_confirmation_that_writes_nothing_still_audits_what_it_compared() -> R {
    let a = app().await?;
    let (s, _) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    let plan = preview(&a, TRACKER).await?;
    assert!(actions(&plan).iter().all(|x| x == "unchanged"), "{plan}");
    let before = audit_rows(&a, "cycle_import", "read").await?.len();
    let (s, done) = post(
        &a,
        "/profiles/alex/cycle/import",
        json!({"csv": TRACKER, "fingerprint": plan["fingerprint"], "resolutions": {}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{done}");
    assert_eq!(done["document_id"], Value::Null, "{done}");
    let rows = audit_rows(&a, "cycle_import", "read").await?;
    assert_eq!(rows.len(), before + 1, "the confirmation's comparison is audited");
    assert_eq!(rows.last().map(Vec::len), Some(6), "{rows:?}");
    Ok(())
}

#[tokio::test]
async fn cr3_a_refused_confirmation_stores_no_file() -> R {
    let a = app().await?;
    let (s, _) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    let csv = "date,flow\n2026-09-01,light\n";
    let sha = csvi::parse_csv(csv.as_bytes())?.sha256;
    let owner = ownhealth_core::blobs::BlobOwner::Profile(a.family.profile("alex"));
    // a reason past the limit, and a stale fingerprint: both refused before any byte is stored
    let (s, body) = import(&a, csv, json!({"2": "replace"}), Some(&"r".repeat(501))).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(!a.rt.blobs.exists(owner, &sha), "a refused reason left the file");
    let (s, body) = post(
        &a,
        "/profiles/alex/cycle/import",
        json!({"csv": csv, "fingerprint": "0".repeat(64), "resolutions": {"2": "replace"}, "reason": "Synthetic"}),
    )
    .await?;
    assert_eq!(body["detail"]["code"], "stale_preview", "{s} {body}");
    assert!(!a.rt.blobs.exists(owner, &sha), "a stale confirmation left the file");
    // control: the accepted confirmation stores it
    let (s, body) = import(&a, csv, json!({"2": "replace"}), Some("Synthetic")).await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert!(a.rt.blobs.exists(owner, &sha));
    Ok(())
}

#[tokio::test]
async fn cr3_one_item_id_names_one_day_and_one_period() -> R {
    let a = app().await?;
    let csv = "record,date,flow,start,end,item_id\n\
               day,2026-09-10,light,,,tracker-1\n\
               day,2026-09-12,light,,,tracker-1\n\
               period,,,2026-09-10,2026-09-12,tracker-1\n";
    let plan = preview(&a, csv).await?;
    assert_eq!(actions(&plan), vec!["invalid", "invalid", "new"], "{plan}");
    for row in 0..2 {
        assert_eq!(plan["rows"][row]["problems"][0]["code"], "duplicate_item_id", "{plan}");
    }
    assert_eq!(
        plan["rows"][0]["problems"][0]["message"],
        "This row has the same item_id as line 3."
    );
    Ok(())
}

// Every path that reads a file, or a record that cites it, applies the file route's rule to a cycle
// file that was also read as a CGM export: the REST list, the file route, the MCP cycle tools (a
// record citing a file the caller cannot open is not shown), a correction that inherits the record's
// other fields from the file's version, and the ZIP export. A grant with the cycle gate and without
// read:wearables gets none of it; a grant with both gets all of it.
#[tokio::test]
async fn every_read_path_keeps_a_cycle_and_cgm_file_behind_both_gates() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let (s, done) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc: Uuid = done["document_id"].as_str().context("document")?.parse()?;
    // the original file's member of a ZIP export (`files/{sha}/{filename}`)
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    let member = format!("files/{sha}/cycle.csv");
    // A CGM import records its vendor. MCP serves a wearable file only from a provider it serves, so
    // a file with no vendor would be hidden from every reader and the open case would prove nothing.
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' \
         where id = $1",
    )
    .bind(doc)
    .execute(&a.rt.pool)
    .await?;
    // An agent's reviewed correction of one day changes its pain and keeps the rest of the version
    // the file brought in.
    let (old_id, date): (Uuid, chrono::NaiveDate) = sqlx::query_as(
        "select e.id, e.entry_date from cycle_entry e join src s on s.id = e.src_id \
         where e.profile_id = $1 and e.status = 'current' and s.document_id = $2 order by e.entry_date limit 1",
    )
    .bind(alex)
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    let mut tx = a.rt.pool.begin().await?;
    let owner = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let old = ownhealth_core::private_records::list_cycle_entries(
        &mut tx,
        &owner,
        &ownhealth_core::private_records::CycleListFilter::default(),
    )
    .await?
    .into_iter()
    .find(|e| e.id == old_id)
    .context("the imported day")?;
    let corrected = ownhealth_core::private_records::correct_cycle_entry(
        &mut tx,
        &owner,
        old_id,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date,
            flow: old.flow.clone(),
            pain: Some(3),
            symptoms: old.symptoms.clone(),
            note: old.note.clone(),
            sensitivity: Vec::new(),
        },
        None,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::new("agent_proposal")),
        "person",
        "Synthetic correction",
    )
    .await?;
    tx.commit().await?;
    let successor = corrected.id.to_string();

    for (categories, opens) in [
        (&["read:records", "read:sensitive"][..], false),
        (&["read:records", "read:sensitive", "read:wearables"][..], true),
    ] {
        sqlx::query(
            "insert into profile_grant (user_id, profile_id, role, categories) values ($1, $2, 'caregiver', $3) \
             on conflict (user_id, profile_id) do update set role = 'caregiver', categories = $3",
        )
        .bind(a.family.user("sam"))
        .bind(alex)
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
        let mut paths: Vec<(&str, bool)> = Vec::new();
        // REST: the document list and the file
        let (_, list) = req(&a, "sam", Method::GET, "/profiles/alex/documents", None).await?;
        paths.push(("REST documents list", list.to_string().contains(&doc.to_string())));
        let (s, _, _) = raw(&a, "sam", Method::GET, &format!("/documents/{doc}/file"), None).await?;
        // `doc` is an ordinary `wearables` document (`scope = "read:wearables"`), so lacking
        // `read:wearables` returns 403 Forbidden (only `CYCLE_DATA` hides existence with 404).
        assert_eq!(
            s,
            if opens { StatusCode::OK } else { StatusCode::FORBIDDEN },
            "{categories:?}: REST file status"
        );
        paths.push(("REST file", s == StatusCode::OK));
        // MCP: the corrected day, in the list and in the history, inherits the file's gate
        let sam = token(&a, "sam", &["alex"], &[], "full").await?;
        let listed = tool(&a, &sam, "list_cycle_entries", json!({"profile": "alex", "limit": 100})).await?;
        assert_eq!(tool_error(&listed), None, "{categories:?}: {listed}");
        paths.push(("MCP list_cycle_entries", listed.to_string().contains(&successor)));
        let history = tool(
            &a,
            &sam,
            "get_cycle_history",
            json!({"profile": "alex", "from": date.to_string(), "to": date.to_string()}),
        )
        .await?;
        assert_eq!(tool_error(&history), None, "{categories:?}: {history}");
        // the history names no day by itself: the days it counts are what it read
        let logged = history["structuredContent"]["data"]["coverage"]["logged"]
            .as_u64()
            .context("coverage")?;
        paths.push(("MCP get_cycle_history", logged > 0));
        // ZIP: the archive a caller with this grant's reach gets (the export route's `ExportReach::of`)
        let mut tx = a.rt.pool.begin().await?;
        let perm = effective_permission(
            &mut tx,
            &Principal::session(a.family.user("sam"), a.family.household_id),
            alex,
        )
        .await?;
        let tmp = tempfile::NamedTempFile::new()?;
        ownhealth_ops::export::export_profile_for(
            &mut tx,
            &a.rt.blobs,
            alex,
            tmp.as_file(),
            "zip",
            ownhealth_ops::export::ExportReach::of(&perm),
        )
        .await?;
        tx.rollback().await?;
        let bytes = std::fs::read(tmp.path())?;
        let members = ownhealth_auth::testing::unzip(&bytes)?;
        // Under Option A, `doc` is an ordinary `wearables` document (so ZIP export includes it for
        // any manager, matching d30a8392), while the cycle records backed by `doc` (`old_id` and
        // its correction `successor`) stay behind both gates (`cycle_cgm`).
        let original = members.get(&member).cloned();
        assert_eq!(
            original.as_deref(),
            Some(TRACKER.as_bytes()),
            "{categories:?}: ordinary wearables document stays in ZIP export"
        );
        let cycle_entry_ids: std::collections::HashSet<String> = members
            .get("ownhealth/cycle_entry.ndjson")
            .map(|body| String::from_utf8_lossy(body).into_owned())
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let row: Value = serde_json::from_str(line).context("cycle_entry.ndjson row")?;
                row.get("id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .context("cycle_entry.ndjson row id")
            })
            .collect::<anyhow::Result<_>>()?;
        assert_eq!(
            cycle_entry_ids.contains(&old_id.to_string()),
            opens,
            "{categories:?}: ownhealth/cycle_entry.ndjson row id for predecessor {old_id}: {cycle_entry_ids:?}"
        );
        assert_eq!(
            cycle_entry_ids.contains(&successor),
            opens,
            "{categories:?}: ownhealth/cycle_entry.ndjson row id for correction {successor}: {cycle_entry_ids:?}"
        );
        let zip: String = members
            .into_iter()
            .map(|(name, body)| format!("{name}\n{}\n", String::from_utf8_lossy(&body)))
            .collect();
        paths.push(("ZIP export predecessor", zip.contains(&old_id.to_string())));
        paths.push(("ZIP export correction", zip.contains(&successor)));
        let wrong: Vec<&str> = paths
            .iter()
            .filter(|(_, shown)| *shown != opens)
            .map(|(p, _)| *p)
            .collect();
        assert!(
            wrong.is_empty(),
            "with {categories:?}, these paths do not follow the file's gates: {wrong:?}"
        );
    }
    Ok(())
}

// A correction in flight while the first page pins its cutoff, and committed before the next page:
// every page reads the store as it stood at the first, so the corrected day shows once, as the
// version that was current then, and its replacement does not show.
#[tokio::test]
async fn a_correction_committed_between_pages_shows_one_version() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let (s, done) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let expected_before: Vec<String> = sqlx::query_scalar(
        "select id::text from cycle_entry where profile_id = $1 and status = 'current' \
         order by entry_date desc, id",
    )
    .bind(alex)
    .fetch_all(&a.rt.pool)
    .await?;
    // the oldest day: the list is newest first, so it is on a later page than the first
    let old = sqlx::query_as::<_, (Uuid, chrono::NaiveDate)>(
        "select id, entry_date from cycle_entry where profile_id = $1 and status = 'current' \
         order by entry_date, id limit 1",
    )
    .bind(alex)
    .fetch_one(&a.rt.pool)
    .await?;
    let mut writer = a.rt.pool.begin().await?;
    let owner = effective_permission(
        &mut writer,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let replacement = ownhealth_core::private_records::correct_cycle_entry(
        &mut writer,
        &owner,
        old.0,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: old.1,
            flow: Some("heavy".into()),
            pain: Some(4),
            symptoms: Vec::new(),
            note: None,
            sensitivity: Vec::new(),
        },
        None,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::new("manual")),
        "person",
        "Synthetic correction",
    )
    .await?;
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let first = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex", "limit": 1})).await?;
    assert_eq!(tool_error(&first), None, "{first}");
    writer.commit().await?;
    let mut seen_ids: Vec<String> = first["structuredContent"]["data"]["records"]
        .as_array()
        .context("records")?
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect();
    let mut cursor = first["structuredContent"]["next_cursor"].as_str().map(str::to_string);
    let mut pages = 1;
    while let Some(c) = cursor {
        let next = tool(
            &a,
            &full,
            "list_cycle_entries",
            json!({"profile": "alex", "limit": 1, "cursor": c}),
        )
        .await?;
        assert_eq!(tool_error(&next), None, "{next}");
        seen_ids.extend(
            next["structuredContent"]["data"]["records"]
                .as_array()
                .context("records")?
                .iter()
                .filter_map(|r| r["id"].as_str().map(str::to_string)),
        );
        cursor = next["structuredContent"]["next_cursor"].as_str().map(str::to_string);
        pages += 1;
        anyhow::ensure!(pages < 500, "the pages never end");
    }
    assert_eq!(
        seen_ids, expected_before,
        "paged snapshot must match the exact ordered pre-commit IDs without duplicates or replacement"
    );
    // control: a fresh read after the commit sees the exact updated ordered IDs
    let expected_after: Vec<String> = expected_before
        .iter()
        .map(|id| {
            if id == &old.0.to_string() {
                replacement.id.to_string()
            } else {
                id.clone()
            }
        })
        .collect();
    let fresh = tool(
        &a,
        &full,
        "list_cycle_entries",
        json!({"profile": "alex", "limit": 100}),
    )
    .await?;
    let fresh_ids: Vec<String> = fresh["structuredContent"]["data"]["records"]
        .as_array()
        .context("records")?
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(fresh_ids, expected_after, "{fresh}");
    Ok(())
}

// The same file read again names a row without an item by its line: a day moved since that import
// is still that row's record, so the preview compares the two instead of offering a second day on the
// row's old date. A line the file never imported still adds its day.
#[tokio::test]
async fn a_reimported_row_finds_the_day_it_brought_after_that_day_moved() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = "date,flow\n2026-09-02,light\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let (id, src): (Uuid, String) =
        sqlx::query_as("select id, src_id from cycle_entry where profile_id = $1 and entry_date = '2026-09-02'")
            .bind(alex)
            .fetch_one(&a.rt.pool)
            .await?;
    let import_ref: Option<String> = sqlx::query_scalar("select import_ref from src where id = $1")
        .bind(&src)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(import_ref.as_deref(), Some("line:2"));
    let mut tx = a.rt.pool.begin().await?;
    let owner = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let moved = ownhealth_core::private_records::correct_cycle_entry(
        &mut tx,
        &owner,
        id,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 9, 3).context("date")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: Vec::new(),
            note: None,
            sensitivity: Vec::new(),
        },
        None,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::new("manual")),
        "person",
        "Synthetic: the day was a day late",
    )
    .await?;
    tx.commit().await?;
    let plan = preview(&a, csv).await?;
    assert_eq!(actions(&plan), vec!["conflict"], "{plan}");
    assert_eq!(plan["rows"][0]["existing"]["id"], json!(moved.id.to_string()), "{plan}");
    // control: a file with one more line adds that line's day
    let plan = preview(&a, "date,flow\n2026-09-02,light\n2026-09-10,heavy\n").await?;
    assert_eq!(
        actions(&plan),
        vec!["new", "new"],
        "another file is another file: {plan}"
    );
    Ok(())
}

// One entry fits the default budget whatever its note holds: a note whose escaped JSON would not fit
// is cut, and says so; the entry and its cursor stay.
#[tokio::test]
async fn one_cycle_entry_fits_the_budget_whatever_its_note_holds() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    let perm = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let note = "\u{1}".repeat(ownhealth_core::private_records::CYCLE_NOTE_MAX_CHARS);
    for date in ["2026-09-01", "2026-09-02"] {
        let entry: ownhealth_core::private_records::CycleEntryIn =
            serde_json::from_value(json!({"profile_id": alex, "date": date, "flow": "light", "note": note}))?;
        ownhealth_core::private_records::add_cycle_entry(
            &mut tx,
            &perm,
            &entry,
            &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
                profile_id: Some(alex),
                ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
            }),
            "person",
        )
        .await?;
    }
    tx.commit().await?;
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let r = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex", "limit": 1})).await?;
    assert_eq!(tool_error(&r), None, "{r}");
    let env = &r["structuredContent"];
    let records = env["data"]["records"].as_array().context("records")?;
    assert_eq!(records.len(), 1, "{env}");
    assert_eq!(records[0]["fields"]["note"]["truncated"], true);
    assert!(env["next_cursor"].is_string(), "the other entry is on the next page");
    assert!(
        env["budget"]["tokens_est"].as_u64().is_some_and(|t| t <= 4000),
        "{}",
        env["budget"]
    );
    Ok(())
}

#[tokio::test]
async fn cr3_mcp_history_bounds_the_days_a_long_cycle_names_and_audits_them() -> R {
    let a = app().await?;
    let mut csv = String::from("date,flow\n");
    let start = chrono::NaiveDate::from_ymd_opt(2025, 1, 1).context("date")?;
    for i in 0..400 {
        let flow = if i == 0 { "heavy" } else { "none" };
        csv.push_str(&format!("{},{flow}\n", start + chrono::Duration::days(i)));
    }
    let (s, body) = import(&a, &csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let r = tool(
        &a,
        &full,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2025-01-01", "to": "2026-02-04"}),
    )
    .await?;
    assert_eq!(tool_error(&r), None, "{r}");
    let env = &r["structuredContent"];
    let cycle = &env["data"]["logged_cycles"][0];
    let named: Vec<String> = cycle["entry_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert_eq!(named.len(), 3, "{cycle}");
    assert_eq!(cycle["entry_ids_more"], 397, "{cycle}");
    assert_eq!(env["data"]["logged_cycles_total"], 1, "{env}");
    assert!(
        env["budget"]["tokens_est"].as_u64().is_some_and(|t| t <= 4000),
        "{}",
        env["budget"]
    );
    // The audit row names the days the answer named, and no other.
    let ids: Vec<String> = sqlx::query_scalar(
        "select coalesce(resource_ids, '{}') from audit_event where tool = 'get_cycle_history' order by id desc limit 1",
    )
    .fetch_one(&a.rt.pool)
    .await?;
    let mut named_sorted = named.clone();
    named_sorted.sort();
    assert_eq!(ids, named_sorted);
    Ok(())
}

#[tokio::test]
async fn cr3_an_identical_retry_after_approval_gets_its_receipt() -> R {
    let a = app().await?;
    let (s, _) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let list = tool(
        &a,
        &full,
        "list_cycle_entries",
        json!({"profile": "alex", "from": "2026-09-01", "to": "2026-09-01"}),
    )
    .await?;
    let row = &list["structuredContent"]["data"]["records"][0];
    let args = json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "cycle_entry", "op": "correct",
                      "target": {"id": row["id"], "version": row["version"]}, "reason": "Synthetic",
                      "fields": {"pain": 5}});
    let first = tool(&a, &full, "propose_change", args.clone()).await?;
    assert_eq!(tool_error(&first), None, "{first}");
    let proposal = first["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("proposal")?
        .to_string();
    let (s, body) = post(&a, &format!("/review/{proposal}/accept"), json!({})).await?;
    assert!(s.is_success(), "{s} {body}");
    // the target is no longer current, but the same request is the same proposal
    let again = tool(&a, &full, "propose_change", args).await?;
    assert_eq!(tool_error(&again), None, "{again}");
    assert_eq!(
        again["structuredContent"]["data"]["proposal_id"],
        json!(proposal),
        "{again}"
    );
    Ok(())
}

#[tokio::test]
async fn cr3_an_mcp_note_of_spaces_shows_as_no_note() -> R {
    let a = app().await?;
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let r = tool(
        &a,
        &full,
        "propose_change",
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "cycle_entry", "op": "add",
               "reason": "Synthetic", "fields": {"date": "2026-10-02", "flow": "light", "note": "   "}}),
    )
    .await?;
    assert_eq!(tool_error(&r), None, "{r}");
    let proposal = r["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("proposal")?;
    let payload: Value = sqlx::query_scalar("select payload from review_item where id = $1::uuid")
        .bind(proposal)
        .fetch_one(&a.rt.pool)
        .await?;
    // The review card shows next_fields in place of the draft's value: null shows no note, where the
    // draft still holds the spaces the agent sent.
    assert_eq!(payload["next_fields"].get("note"), Some(&Value::Null), "{payload}");
    let (s, body) = post(&a, &format!("/review/{proposal}/accept"), json!({})).await?;
    assert!(s.is_success(), "{s} {body}");
    let note: Option<String> =
        sqlx::query_scalar("select note from cycle_entry where profile_id = $1 and entry_date = '2026-10-02'")
            .bind(a.family.profile("alex"))
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(note, None);
    Ok(())
}

#[tokio::test]
async fn cr3_a_refused_proposal_value_is_never_echoed() -> R {
    let a = app().await?;
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let marker = "SYNTHETIC-ECHO-7781";
    let r = tool(
        &a,
        &full,
        "propose_change",
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "cycle_entry", "op": "add",
               "reason": "Synthetic", "fields": {"date": "2026-10-01", "flow": marker}}),
    )
    .await?;
    assert_eq!(tool_error(&r).as_deref(), Some("bad_input"), "{r}");
    assert_eq!(r["structuredContent"]["field"], "fields.flow", "{r}");
    assert!(!r.to_string().contains(marker), "{r}");
    assert!(
        r["structuredContent"]["fix"]
            .as_str()
            .unwrap_or_default()
            .contains("light"),
        "{r}"
    );
    Ok(())
}

#[tokio::test]
async fn cr3_a_legacy_emergency_grant_cannot_download_the_cycle_history() -> R {
    let a = app().await?;
    let (s, _) = post_as(
        &a,
        "sam",
        "/profiles/lucia/cycle/intervals",
        json!({"start_on": "2026-09-01"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED);
    // The download is CSV, not JSON: read it raw.
    let (s, _, _) = raw(&a, "sam", Method::GET, "/profiles/lucia/cycle/export", None).await?;
    assert_eq!(s, StatusCode::OK, "control: Sam's own grant downloads it");
    let changed = sqlx::query(
        "update profile_grant set break_glass = true, expires_at = now() + interval '14 days' \
         where user_id = $1 and profile_id = $2",
    )
    .bind(a.family.user("sam"))
    .bind(a.family.profile("lucia"))
    .execute(&a.rt.pool)
    .await?;
    assert_eq!(
        changed.rows_affected(),
        1,
        "Sam's guardian grant on Lucía is now an emergency grant"
    );
    let (s, bytes, _) = raw(&a, "sam", Method::GET, "/profiles/lucia/cycle/export", None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{}", String::from_utf8_lossy(&bytes));
    Ok(())
}

#[tokio::test]
async fn cr3_a_file_of_control_characters_within_the_csv_limit_is_accepted() -> R {
    let a = app().await?;
    let note = "\u{1}".repeat(3_800);
    let mut csv = String::from("date,flow,note\n");
    let start = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).context("date")?;
    for i in 0..150 {
        csv.push_str(&format!("{},light,{note}\n", start + chrono::Duration::days(i)));
    }
    assert!(csv.len() < csvi::CSV_MAX_BYTES);
    assert!(json!({"csv": csv}).to_string().len() > 3 * csvi::CSV_MAX_BYTES);
    let (s, body) = post(&a, "/profiles/alex/cycle/import/preview", json!({"csv": csv})).await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    Ok(())
}

#[tokio::test]
async fn cr3_the_history_audit_names_the_periods_its_cycles_cite() -> R {
    let a = app().await?;
    let (s, _) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    let (s, h) = get(
        &a,
        // the August cycle ends on August 31, the day before the September period starts
        "/profiles/alex/cycle/history?from=2026-08-31&to=2026-09-30&as_of=2026-09-30",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{h}");
    let cited: Vec<String> = h["period_cycles"][0]["interval_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert_eq!(cited.len(), 2, "{h}");
    assert_eq!(
        h["intervals"].as_array().map(Vec::len),
        Some(1),
        "only September is in range: {h}"
    );
    let rows = audit_rows(&a, "cycle_history", "read").await?;
    let audited = rows.last().context("audit row")?;
    for id in &cited {
        assert!(audited.contains(id), "{id} not in {audited:?}");
    }
    Ok(())
}

#[tokio::test]
async fn cr3_an_inverted_period_range_is_refused() -> R {
    let a = app().await?;
    let (s, _) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    let (s, body) = get(&a, "/profiles/alex/cycle/intervals?from=2026-09-03&to=2026-09-02").await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (s, body) = get(&a, "/profiles/alex/cycle/intervals?from=2026-09-02&to=2026-09-03").await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().map(Vec::len), Some(1));
    Ok(())
}

#[tokio::test]
async fn cr3_a_period_past_year_9999_is_refused() -> R {
    let a = app().await?;
    let (s, body) = post(
        &a,
        "/profiles/alex/cycle/intervals",
        json!({"start_on": "+10000-01-01", "start_precision": "year"}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (s, body) = post(
        &a,
        "/profiles/alex/cycle/intervals",
        json!({"start_on": "9999-01-01", "start_precision": "year"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (_, bytes, _) = raw(&a, "alex", Method::GET, "/profiles/alex/cycle/export", None).await?;
    let plan = preview(&a, std::str::from_utf8(&bytes)?).await?;
    assert_eq!(actions(&plan), vec!["unchanged"], "{plan}");
    Ok(())
}

#[tokio::test]
async fn cr3_a_replacement_whose_date_was_taken_meanwhile_is_stale() -> R {
    let a = app().await?;
    let (s, _) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED);
    // The tracker moved d-0929 to the 20th, which is free when the plan reads it.
    let csv = "date,flow,item_id\n2026-09-20,medium,d-0929\n";
    let mut c = a.rt.pool.acquire().await?;
    let perm = effective_permission(
        &mut c,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        a.family.profile("alex"),
    )
    .await?;
    let parsed = csvi::parse_csv(csv.as_bytes())?;
    let plan = csvi::plan_import(&mut c, &perm, &parsed).await?;
    assert_eq!(plan.rows[0].action, csvi::Action::Conflict);
    let (s, body) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-09-20", "flow": "light", "pain": null, "symptoms": [], "note": null}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let mut tx = a.rt.pool.begin().await?;
    let doc: Uuid = sqlx::query_scalar("select id from document where profile_id = $1 limit 1")
        .bind(a.family.profile("alex"))
        .fetch_one(&mut *tx)
        .await?;
    let source = csvi::ImportSource {
        user_id: Some(a.family.user("alex")),
        document_id: doc,
        reason: "Synthetic",
    };
    let choices: std::collections::BTreeMap<usize, csvi::Resolution> =
        [(2usize, csvi::Resolution::Replace)].into_iter().collect();
    let err = csvi::commit_import(&mut tx, &perm, &parsed, &plan, &choices, &source)
        .await
        .expect_err("the 20th is taken now");
    assert_eq!(err.coded_code(), Some("stale_preview"), "{err}");
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn cr3_a_day_with_a_date_alone_exports_and_reads_back_unchanged() -> R {
    let a = app().await?;
    let (s, body) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-09-05", "flow": null, "pain": null, "symptoms": [], "note": null}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (_, bytes, _) = raw(&a, "alex", Method::GET, "/profiles/alex/cycle/export", None).await?;
    let plan = preview(&a, std::str::from_utf8(&bytes)?).await?;
    assert_eq!(actions(&plan), vec!["unchanged"], "{plan}");
    // a third-party row with a date alone still says what it lacks
    let plan = preview(&a, "date,flow\n2026-09-06,\n").await?;
    assert_eq!(plan["rows"][0]["problems"][0]["code"], "empty_day", "{plan}");
    Ok(())
}

// The lock order of `lock_set.rs`: a withdrawal takes the period lock before the document row, as an
// import does before it files its document. One that took it after the row would hold the row while it
// waits for an import that files the same bytes, and that import would wait for the row.
#[tokio::test]
async fn withdrawal_waits_for_the_period_lock_before_it_locks_the_file() -> R {
    let a = app().await?;
    let (s, done) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc: Uuid = done["document_id"].as_str().context("document")?.parse()?;
    let profile = a.family.profile("alex");
    let mut import = a.rt.pool.begin().await?;
    ownhealth_core::cycle_history::lock_profile_periods(&mut import, profile).await?;
    let pool = a.rt.pool.clone();
    let withdrawal = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut tx, doc, "Synthetic").await?;
        tx.rollback().await?;
        anyhow::Ok(())
    });
    let key = format!(
        "ownhealth:exports:{}:{profile}",
        ownhealth_core::cycle_history::PERIOD_LOCK_KIND
    );
    let mut waiting = false;
    for _ in 0..200 {
        waiting = sqlx::query_scalar(
            "select exists (select 1 from pg_locks l join pg_stat_activity a on a.pid = l.pid \
             where l.locktype = 'advisory' and not l.granted and a.datname = current_database() \
             and l.objid = (hashtextextended($1, 0) & 4294967295)::oid)",
        )
        .bind(&key)
        .fetch_one(&a.rt.pool)
        .await?;
        if waiting {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(waiting, "the withdrawal never waited for the period lock");
    let free: Option<Uuid> = sqlx::query_scalar("select id from document where id = $1 for update skip locked")
        .bind(doc)
        .fetch_optional(&a.rt.pool)
        .await?;
    assert_eq!(free, Some(doc), "the withdrawal locked the file before the period lock");
    import.rollback().await?;
    withdrawal.await??;
    Ok(())
}

#[tokio::test]
async fn cr3_a_withdrawal_holds_the_import_lock_until_it_commits() -> R {
    let a = app().await?;
    let (s, done) = import(&a, TRACKER, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc: Uuid = done["document_id"].as_str().context("document")?.parse()?;
    let mut withdrawal = a.rt.pool.begin().await?;
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut withdrawal, doc, "Synthetic").await?;
    let mut import = a.rt.pool.begin().await?;
    let free: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "ownhealth:exports:{}:{}",
            ownhealth_core::cycle_history::PERIOD_LOCK_KIND,
            a.family.profile("alex")
        ))
        .fetch_one(&mut *import)
        .await?;
    assert!(!free, "an import could plan while the withdrawal is open");
    withdrawal.rollback().await?;
    import.rollback().await?;
    Ok(())
}

// A period row that overlaps two stored periods has no single target, but the preview compared it
// with both: the read audits of the preview and of a confirmation that adds another day name both.
#[tokio::test]
async fn cr6_every_stored_period_a_row_was_compared_with_is_audited() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut c = a.rt.pool.acquire().await?;
    let first = insert_interval(&mut c, alex, ("2026-09-01", "day", Some("2026-09-03")), None).await?;
    let second = insert_interval(&mut c, alex, ("2026-09-06", "day", Some("2026-09-08")), None).await?;
    drop(c);
    let csv = "record,date,flow,start,end\nperiod,,,2026-09-01,2026-09-20\nday,2026-10-05,light,,\n";
    let plan = preview(&a, csv).await?;
    assert_eq!(actions(&plan), vec!["invalid", "new"], "{plan}");
    let mut both = vec![first.to_string(), second.to_string()];
    both.sort();
    let rows = audit_rows(&a, "cycle_import", "read").await?;
    assert_eq!(rows.last(), Some(&both), "the preview's audit: {rows:?}");
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let rows = audit_rows(&a, "cycle_import", "read").await?;
    // the import's own preview, then its confirmation
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows.iter().all(|ids| *ids == both), "{rows:?}");
    Ok(())
}

// An as_of outside the cycle calendar is refused whether or not the window is given; a valid
// historical as_of is still answered.
#[tokio::test]
async fn cr6_an_as_of_outside_the_cycle_calendar_is_refused_with_an_explicit_window() -> R {
    let a = app().await?;
    for uri in [
        "/profiles/alex/cycle/history?from=2026-01-01&to=2026-12-31&as_of=0000-12-31",
        "/profiles/alex/cycle/history?to=2026-12-31&as_of=0000-12-31",
        "/profiles/alex/cycle/history?as_of=0000-12-31",
    ] {
        let (s, body) = get(&a, uri).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {body}");
        assert!(body.to_string().contains("as_of"), "{uri}: {body}");
    }
    let (s, body) = get(
        &a,
        "/profiles/alex/cycle/history?from=2026-01-01&to=2026-12-31&as_of=0001-01-01",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["as_of"], "0001-01-01", "{body}");
    Ok(())
}

// A correction that names only a new end keeps the end's precision. A month-precision end moved to
// the middle of a month is refused, and the refusal names the field and the rule.
#[tokio::test]
async fn an_mcp_end_inside_a_month_known_end_is_refused() -> R {
    let a = app().await?;
    let (s, period) = post(
        &a,
        "/profiles/alex/cycle/intervals",
        json!({"start_on": "2025-11-01", "end_on": "2025-11-30", "start_precision": "month", "end_precision": "month"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{period}");
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let h = tool(
        &a,
        &full,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2025-11-01", "to": "2025-11-30"}),
    )
    .await?;
    let row = &h["structuredContent"]["data"]["periods"][0];
    let target = json!({"id": row["id"], "version": row["version"]});
    let propose = |fields: Value| {
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "cycle_interval", "op": "correct",
               "target": target, "reason": "Synthetic", "fields": fields})
    };
    let r = tool(&a, &full, "propose_change", propose(json!({"end_on": "2025-11-20"}))).await?;
    assert_eq!(tool_error(&r).as_deref(), Some("bad_input"), "{r}");
    assert_eq!(r["structuredContent"]["field"], "fields.end_on", "{r}");
    assert!(r.to_string().contains("last day of its month"), "{r}");
    // control: the same end with a new precision is a proposal
    let r = tool(
        &a,
        &full,
        "propose_change",
        propose(json!({"end_on": "2025-11-20", "end_precision": "day"})),
    )
    .await?;
    assert_eq!(tool_error(&r), None, "{r}");
    Ok(())
}

/// Grant `user` on `profile` a specific role and categories, returning a clean starting grant.
async fn set_grant(a: &App, user: &str, profile: &str, role: &str, categories: &[&str]) -> R {
    let uid = a.family.user(user);
    let pid = a.family.profile(profile);
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories) values ($1, $2, $3, $4) \
         on conflict (user_id, profile_id) do update set role = excluded.role, categories = excluded.categories",
    )
    .bind(pid)
    .bind(uid)
    .bind(role)
    .bind(categories)
    .execute(&a.rt.pool)
    .await?;
    Ok(())
}

// Major 1: REST cycle read paths must exclude CGM-gated cycle records for callers without
// read:wearables, matching MCP's hidden_record_sources rule.
#[tokio::test]
async fn cr7_m1_rest_cycle_reads_hide_cgm_gated_records_without_wearables() -> R {
    let a = app().await?;
    let csv = concat!(
        "record,date,flow,start,end\n",
        "day,2026-08-01,heavy,,\n",
        "day,2026-08-29,heavy,,\n",
        "period,,,2026-08-01,2026-08-04\n",
        "period,,,2026-08-29,2026-09-01\n",
    );
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc_id: Uuid = done["document_id"].as_str().context("document_id")?.parse()?;
    // Tag the cycle CSV document as a CGM CSV too -> requires CYCLE_CGM_DATA (including read:wearables).
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
        .bind(doc_id)
        .execute(&a.rt.pool)
        .await?;

    let (s, full_hist) = get(&a, "/profiles/alex/cycle/history?from=2026-08-01&to=2026-09-30").await?;
    assert_eq!(s, StatusCode::OK, "{full_hist}");
    let entry_id = full_hist["entries"][0]["id"].as_str().context("entry id")?.to_string();
    let interval_id = full_hist["intervals"][0]["id"]
        .as_str()
        .context("interval id")?
        .to_string();
    assert_eq!(full_hist["entries"].as_array().map(Vec::len), Some(2));
    assert_eq!(full_hist["intervals"].as_array().map(Vec::len), Some(2));

    // Grant sam read:records + read:sensitive (CYCLE_DATA) WITHOUT read:wearables.
    set_grant(&a, "sam", "alex", "viewer", &["read:records", "read:sensitive"]).await?;

    let (s, hist) = req(
        &a,
        "sam",
        Method::GET,
        "/profiles/alex/cycle/history?from=2026-08-01&to=2026-09-30",
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{hist}");
    assert_eq!(
        hist["entries"],
        json!([]),
        "CGM-gated entries hidden from history: {hist}"
    );
    assert_eq!(
        hist["intervals"],
        json!([]),
        "CGM-gated intervals hidden from history: {hist}"
    );
    assert_eq!(hist["logged_cycles"], json!([]), "{hist}");
    assert_eq!(hist["period_cycles"], json!([]), "{hist}");

    let (s, intervals) = req(&a, "sam", Method::GET, "/profiles/alex/cycle/intervals", None).await?;
    assert_eq!(s, StatusCode::OK, "{intervals}");
    assert_eq!(intervals["items"], json!([]), "{intervals}");

    let (s, one_interval) = req(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/cycle/intervals/{interval_id}"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{one_interval}");

    let (s, versions) = req(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/cycle/{entry_id}/versions"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{versions}");

    let (s, raw_export, _) = raw(&a, "sam", Method::GET, "/profiles/alex/cycle/export", None).await?;
    assert_eq!(s, StatusCode::OK);
    let export_text = String::from_utf8(raw_export)?;
    assert!(
        !export_text.contains("2026-08-01"),
        "export leaked hidden entry: {export_text}"
    );
    assert!(
        !export_text.contains("2026-08-29"),
        "export leaked hidden period: {export_text}"
    );

    let (s, priv_list) = req(&a, "sam", Method::GET, "/profiles/alex/cycle", None).await?;
    assert_eq!(s, StatusCode::OK, "{priv_list}");
    assert_eq!(priv_list["items"], json!([]), "{priv_list}");
    assert_eq!(priv_list["cycles"], json!([]), "{priv_list}");

    let (s, priv_one) = req(
        &a,
        "sam",
        Method::GET,
        &format!("/profiles/alex/cycle/{entry_id}"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{priv_one}");

    // Control: adding read:wearables restores access on every route.
    set_grant(
        &a,
        "sam",
        "alex",
        "viewer",
        &["read:records", "read:sensitive", "read:wearables"],
    )
    .await?;
    let (s, hist) = req(
        &a,
        "sam",
        Method::GET,
        "/profiles/alex/cycle/history?from=2026-08-01&to=2026-09-30",
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{hist}");
    assert_eq!(hist["entries"].as_array().map(Vec::len), Some(2));
    assert_eq!(hist["intervals"].as_array().map(Vec::len), Some(2));
    Ok(())
}

// Major 2: UUID item_ids use one canonical key across duplicate detection, provenance indexing,
// and record_of lookup, while opaque tracker IDs stay exact-string and day/period stay separate.
#[tokio::test]
async fn cr7_m2_csv_uuid_item_id_is_case_insensitive_and_opaque_is_exact() -> R {
    let a = app().await?;
    let lower = "a1b2c3d4-e5f6-4a7b-8c9d-0e1f2a3b4c5d";
    let upper = lower.to_uppercase();

    // 1. Same UUID in different cases on two day rows in one file -> duplicate_item_id.
    let dup_csv = format!("date,flow,item_id\n2026-08-01,light,{lower}\n2026-08-02,medium,{upper}\n");
    let plan = preview(&a, &dup_csv).await?;
    assert_eq!(actions(&plan), vec!["invalid", "invalid"], "{plan}");
    assert!(
        plan["rows"][0]["problems"].to_string().contains("duplicate_item_id"),
        "{plan}"
    );
    assert!(
        plan["rows"][1]["problems"].to_string().contains("duplicate_item_id"),
        "{plan}"
    );

    // 2. Day and period with the same UUID stay separate identities (no duplicate_item_id).
    let separate_csv = format!(
        "record,date,flow,start,end,item_id\n\
         day,2026-08-01,light,,,{lower}\n\
         period,,,2026-08-01,2026-08-04,{upper}\n"
    );
    let (s, done) = import(&a, &separate_csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");

    // 3. Re-importing the day with UPPERCASE UUID resolves to the same stored record (unchanged, not new).
    let upper_reimport = format!("date,flow,item_id\n2026-08-01,light,{upper}\n");
    let plan = preview(&a, &upper_reimport).await?;
    assert_eq!(actions(&plan), vec!["unchanged"], "{plan}");

    // 4. Moving that day with UPPERCASE UUID is a conflict on the same record, not a new day.
    let upper_moved = format!("date,flow,item_id\n2026-08-03,medium,{upper}\n");
    let plan = preview(&a, &upper_moved).await?;
    assert_eq!(actions(&plan), vec!["conflict"], "{plan}");

    // 5. Opaque tracker IDs stay exact-string (different case -> distinct identities).
    let opaque_csv = "date,flow,item_id\n2026-08-10,light,Tracker-Abc\n2026-08-11,medium,Tracker-abc\n";
    let plan = preview(&a, opaque_csv).await?;
    assert_eq!(actions(&plan), vec!["new", "new"], "{plan}");
    Ok(())
}

// Major 3: MCP reviewer permission guard must check every live corroborating source, not only primary.
#[tokio::test]
async fn cr7_m3_mcp_reviewer_guard_checks_live_corroborating_sources() -> R {
    let a = app().await?;
    // Create a manual day and manual period (primary src is manual, visible without read:wearables).
    let (s, day_res) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-01", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{day_res}");
    let (s, per_res) = post(
        &a,
        "/profiles/alex/cycle/intervals",
        json!({"start_on": "2026-08-01", "end_on": "2026-08-04"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{per_res}");

    // Corroborate both with a CSV import, then tag that CSV document as cgm_csv.
    let csv = "record,date,flow,start,end\nday,2026-08-01,light,,\nperiod,,,2026-08-01,2026-08-04\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
        .bind(doc_id)
        .execute(&a.rt.pool)
        .await?;

    // Proposer (alex, full scopes including read:wearables) proposes corrections to both.
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let list = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex"})).await?;
    let e_row = &list["structuredContent"]["data"]["records"][0];
    let prop_entry = tool(
        &a,
        &full,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": "correct",
            "target": {"id": e_row["id"], "version": e_row["version"]},
            "reason": "Synthetic entry correction",
            "fields": {"flow": "medium"}
        }),
    )
    .await?;
    assert_eq!(tool_error(&prop_entry), None, "{prop_entry}");
    let entry_prop_id = prop_entry["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("entry proposal_id")?
        .to_string();

    let hist = tool(
        &a,
        &full,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2026-08-01", "to": "2026-08-31"}),
    )
    .await?;
    let p_row = &hist["structuredContent"]["data"]["periods"][0];
    let prop_period = tool(
        &a,
        &full,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_interval",
            "op": "correct",
            "target": {"id": p_row["id"], "version": p_row["version"]},
            "reason": "Synthetic period correction",
            "fields": {"end_on": "2026-08-05"}
        }),
    )
    .await?;
    assert_eq!(tool_error(&prop_period), None, "{prop_period}");
    let period_prop_id = prop_period["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("period proposal_id")?
        .to_string();

    // Reviewer sam has caregiver role + read:records + read:sensitive, WITHOUT read:wearables.
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;
    for prop_id in [&entry_prop_id, &period_prop_id] {
        let (s, body) = req(
            &a,
            "sam",
            Method::POST,
            &format!("/review/{prop_id}/accept"),
            Some(json!({})),
        )
        .await?;
        assert!(
            s == StatusCode::NOT_FOUND || s == StatusCode::FORBIDDEN,
            "reviewer without read:wearables must not accept proposal corroborated by CGM doc: {s} {body}"
        );
    }

    // Control: granting read:wearables allows sam to accept both.
    set_grant(
        &a,
        "sam",
        "alex",
        "caregiver",
        &["read:records", "read:sensitive", "read:wearables"],
    )
    .await?;
    for prop_id in [&entry_prop_id, &period_prop_id] {
        let (s, body) = req(
            &a,
            "sam",
            Method::POST,
            &format!("/review/{prop_id}/accept"),
            Some(json!({})),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{prop_id}: {body}");
    }
    Ok(())
}

// Major 4: MCP overlap-conflict error must still reject, but must not disclose a hidden period's dates.
#[tokio::test]
async fn cr7_m4_mcp_overlap_conflict_hides_hidden_period_dates() -> R {
    let a = app().await?;
    let csv = "record,start,end\nperiod,2026-08-01,2026-08-05\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
        .bind(doc_id)
        .execute(&a.rt.pool)
        .await?;

    // Caller without read:wearables cannot read the CGM-gated period, but overlap is still rejected
    // with a generic message that does not disclose 2026-08-01 or 2026-08-05.
    let no_wearables = token(&a, "alex", &["alex"], &["read:wearables"], "full").await?;
    let r = tool(
        &a,
        &no_wearables,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_interval",
            "op": "add",
            "fields": {"start_on": "2026-08-03", "end_on": "2026-08-07"}
        }),
    )
    .await?;
    assert_eq!(tool_error(&r).as_deref(), Some("bad_input"), "{r}");
    let text = r.to_string();
    assert!(!text.contains("2026-08-01"), "disclosed hidden start_on: {text}");
    assert!(!text.contains("2026-08-05"), "disclosed hidden end_on: {text}");

    // Control: caller WITH read:wearables gets the detailed date message.
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let r = tool(
        &a,
        &full,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_interval",
            "op": "add",
            "fields": {"start_on": "2026-08-03", "end_on": "2026-08-07"}
        }),
    )
    .await?;
    assert_eq!(tool_error(&r).as_deref(), Some("bad_input"), "{r}");
    let text = r.to_string();
    assert!(text.contains("2026-08-01") && text.contains("2026-08-05"), "{text}");
    Ok(())
}

// Major 5: MCP pagination cutoff accounts for writers that started a transaction but have no XID yet,
// so a continuation never includes an add that page one did not see.
#[tokio::test]
async fn cr7_m5_mcp_pagination_cutoff_accounts_for_writer_without_xid() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = "date,flow\n2026-08-01,light\n2026-08-10,heavy\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");

    let expected_before: Vec<String> = sqlx::query_scalar(
        "select id::text from cycle_entry where profile_id = $1 and status = 'current' \
         order by entry_date desc, id",
    )
    .bind(alex)
    .fetch_all(&a.rt.pool)
    .await?;

    // Start a writer transaction and run a read-only statement so xact_start is set while backend_xid is NULL.
    let mut writer = a.rt.pool.begin().await?;
    let _: i32 = sqlx::query_scalar("select 1").fetch_one(&mut *writer).await?;
    let owner = effective_permission(
        &mut writer,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;

    // Page 1 runs while writer is open with NO XID yet.
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let first = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex", "limit": 1})).await?;
    assert_eq!(tool_error(&first), None, "{first}");
    let cursor = first["structuredContent"]["next_cursor"]
        .as_str()
        .context("next_cursor")?
        .to_string();

    // Now the writer inserts a day (2026-08-05) that sorts between page 1 (2026-08-10) and page 2 (2026-08-01),
    // and commits. Its recorded_at = now() is writer's xact_start (before page 1 started!).
    let added = ownhealth_core::private_records::add_cycle_entry(
        &mut writer,
        &owner,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 5).context("date")?,
            flow: Some("medium".into()),
            pain: None,
            symptoms: Vec::new(),
            note: None,
            sensitivity: Vec::new(),
        },
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::new("manual")),
        "person",
    )
    .await?;
    writer.commit().await?;

    // Fetch exactly one continuation page with the cursor from page 1: must return exact pre-commit
    // ordered IDs and have no further cursor.
    let mut seen_ids: Vec<String> = first["structuredContent"]["data"]["records"]
        .as_array()
        .context("records")?
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect();
    let page = tool(
        &a,
        &full,
        "list_cycle_entries",
        json!({"profile": "alex", "limit": 1, "cursor": cursor}),
    )
    .await?;
    assert_eq!(tool_error(&page), None, "{page}");
    seen_ids.extend(
        page["structuredContent"]["data"]["records"]
            .as_array()
            .context("records")?
            .iter()
            .filter_map(|r| r["id"].as_str().map(str::to_string)),
    );
    assert!(
        page["structuredContent"]["next_cursor"].is_null(),
        "expected no further cursor after the second page: {page}"
    );
    assert_eq!(
        seen_ids, expected_before,
        "continuation must match exact pre-commit ordered IDs without the writer-without-XID add"
    );

    // Control: a fresh read after commit sees the exact ordered IDs including the added entry.
    let expected_after = vec![
        expected_before[0].clone(),
        added.id.to_string(),
        expected_before[1].clone(),
    ];
    let fresh = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex", "limit": 10})).await?;
    let fresh_ids: Vec<String> = fresh["structuredContent"]["data"]["records"]
        .as_array()
        .context("records")?
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(fresh_ids, expected_after, "{fresh}");
    Ok(())
}

// Outside-diff 1: /review/bulk-accept checks document visibility before review-role error, returning
// the same 404 not_found for hidden and missing documents.
#[tokio::test]
async fn cr7_o1_bulk_accept_hides_hidden_document_before_role_check() -> R {
    let a = app().await?;
    let (s, done) = import(&a, "date,flow\n2026-08-01,light\n", json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let hidden_doc: Uuid = done["document_id"].as_str().context("doc")?.parse()?;

    // Viewer sam has read:records ONLY (no read:sensitive, no review role).
    set_grant(&a, "sam", "alex", "viewer", &["read:records"]).await?;
    let (sh, bh) = req(
        &a,
        "sam",
        Method::POST,
        "/review/bulk-accept",
        Some(json!({"document_id": hidden_doc})),
    )
    .await?;
    let (sm, bm) = req(
        &a,
        "sam",
        Method::POST,
        "/review/bulk-accept",
        Some(json!({"document_id": Uuid::new_v4()})),
    )
    .await?;
    assert_eq!(sh, StatusCode::NOT_FOUND, "{bh}");
    assert_eq!(sh, sm);
    assert_eq!(bh, bm, "hidden doc must match missing doc identically");

    // Control: viewer who CAN see the document still gets 403 forbidden (cannot review).
    set_grant(&a, "sam", "alex", "viewer", &["read:records", "read:sensitive"]).await?;
    let (sv, bv) = req(
        &a,
        "sam",
        Method::POST,
        "/review/bulk-accept",
        Some(json!({"document_id": hidden_doc})),
    )
    .await?;
    assert_eq!(sv, StatusCode::FORBIDDEN, "{bv}");
    Ok(())
}

// Minor 8: commit_import reuses existing cycle_source_link when restoring a retracted document makes
// it live again, while separate files still create separate confirmations.
#[tokio::test]
async fn cr7_m8_commit_import_reuses_link_on_restored_document() -> R {
    let a = app().await?;
    let (s, day) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-01", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{day}");
    let entry_id: Uuid = day["id"].as_str().context("id")?.parse()?;

    let csv1 = "date,flow\n2026-08-01,light\n";
    let (s, done1) = import(&a, csv1, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done1}");
    let doc1: Uuid = done1["document_id"].as_str().context("doc1")?.parse()?;
    let count1: i64 = sqlx::query_scalar("select count(*) from cycle_source_link where entry_id = $1")
        .bind(entry_id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(count1, 1);

    // Retract doc1, then re-import the exact same bytes (restores doc1).
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc1)
        .execute(&a.rt.pool)
        .await?;
    let (s, done2) = import(&a, csv1, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done2}");
    let doc2: Uuid = done2["document_id"].as_str().context("doc2")?.parse()?;
    assert_eq!(doc1, doc2);
    let count2: i64 = sqlx::query_scalar("select count(*) from cycle_source_link where entry_id = $1")
        .bind(entry_id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(
        count2, 1,
        "restoring the document must reuse the existing link, not duplicate it"
    );

    // Control: a different file corroborating the same day still adds its own link.
    let csv2 = "date,flow,note\n2026-08-01,light,\n";
    let (s, done3) = import(&a, csv2, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done3}");
    let count3: i64 = sqlx::query_scalar("select count(*) from cycle_source_link where entry_id = $1")
        .bind(entry_id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(count3, 2, "a different file must add a separate corroboration link");
    Ok(())
}

// Minor 9: item_date_taken includes the colliding record B in compared/audit and fingerprint.
#[tokio::test]
async fn cr7_m9_item_date_taken_audits_and_fingerprints_both_records() -> R {
    let a = app().await?;
    let seed = "date,flow,item_id\n2026-08-01,light,item-a\n2026-08-02,heavy,item-b\n";
    let (s, done) = import(&a, seed, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let (s, hist) = get(&a, "/profiles/alex/cycle/history?from=2026-08-01&to=2026-08-05").await?;
    assert_eq!(s, StatusCode::OK, "{hist}");
    let entries = hist["entries"].as_array().context("entries")?;
    let id_a = entries
        .iter()
        .find(|e| e["date"] == "2026-08-01")
        .and_then(|e| e["id"].as_str())
        .context("id_a")?
        .to_string();
    let id_b = entries
        .iter()
        .find(|e| e["date"] == "2026-08-02")
        .and_then(|e| e["id"].as_str())
        .context("id_b")?
        .to_string();

    let collide = "date,flow,item_id\n2026-08-02,light,item-a\n";
    let plan1 = preview(&a, collide).await?;
    assert_eq!(plan1["rows"][0]["existing"]["id"], id_a, "{plan1}");
    let mut expected = vec![id_a.clone(), id_b.clone()];
    expected.sort();
    let rows = audit_rows(&a, "cycle_import", "read").await?;
    assert_eq!(
        rows.last(),
        Some(&expected),
        "audit must include both A and B: {rows:?}"
    );

    // Correcting B must change the preview fingerprint.
    let (s, corr) = post(
        &a,
        &format!("/profiles/alex/cycle/{id_b}/correct"),
        json!({"date": "2026-08-02", "flow": "medium", "reason": "Synthetic change to B"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{corr}");
    let plan2 = preview(&a, collide).await?;
    assert_ne!(
        plan1["fingerprint"], plan2["fingerprint"],
        "changing B must invalidate the preview fingerprint"
    );
    Ok(())
}

// Minor 10 & 12: new period recorded_at and cycle_source_link linked_at use clock_timestamp().
#[tokio::test]
async fn cr7_m10_m12_period_and_link_timestamps_use_clock_timestamp() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    let tx_now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    let owner = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    let period = ownhealth_core::cycle_history::add_interval(
        &mut tx,
        &owner,
        &ownhealth_core::cycle_history::CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 1).context("date")?,
            end_on: Some(chrono::NaiveDate::from_ymd_opt(2026, 8, 5).context("date")?),
            start_precision: None,
            end_precision: None,
            classification: None,
            sensitivity: Vec::new(),
        },
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::new("manual")),
        "person",
    )
    .await?;
    assert!(
        period.recorded_at > tx_now,
        "period recorded_at ({}) must be > tx_now ({tx_now})",
        period.recorded_at
    );
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    let src_id = ownhealth_core::cycle_history::link_source(
        &mut tx,
        &owner,
        ownhealth_core::cycle_history::CycleRecord::Interval(period.id),
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::new("manual")),
    )
    .await?;
    let linked_at: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("select linked_at from cycle_source_link where interval_id = $1 and src_id = $2")
            .bind(period.id)
            .bind(&src_id)
            .fetch_one(&mut *tx)
            .await?;
    assert!(
        linked_at > tx_now,
        "cycle_source_link linked_at ({linked_at}) must be > tx_now ({tx_now})"
    );
    tx.commit().await?;
    Ok(())
}

// Minor 13: periods starting after as_of are excluded from both intervals and period_cycles in REST and MCP.
#[tokio::test]
async fn cr7_m13_as_of_between_periods_filters_future_starts_in_rest_and_mcp() -> R {
    let a = app().await?;
    let csv = "record,start,end\nperiod,2026-08-01,2026-08-05\nperiod,2026-08-29,2026-09-02\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");

    // REST: as_of = 2026-08-15 (between the two period starts) with window covering both.
    let (s, hist) = get(
        &a,
        "/profiles/alex/cycle/history?from=2026-08-01&to=2026-09-30&as_of=2026-08-15",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{hist}");
    assert_eq!(hist["intervals"].as_array().map(Vec::len), Some(1), "{hist}");
    assert_eq!(hist["intervals"][0]["start_on"], "2026-08-01", "{hist}");
    assert_eq!(
        hist["period_cycles"],
        json!([]),
        "future period must not close a cycle: {hist}"
    );

    // MCP: use a fresh App so the date-relative future period never collides with the REST periods above.
    let a = app().await?;
    let today = chrono::Utc::now().date_naive();
    let p1_start = today - chrono::Duration::days(10);
    let p1_end = p1_start + chrono::Duration::days(3);
    let p2_start = today + chrono::Duration::days(15);
    let p2_end = p2_start + chrono::Duration::days(3);
    let future_csv = format!("record,start,end\nperiod,{p1_start},{p1_end}\nperiod,{p2_start},{p2_end}\n");
    let (s, done) = import(&a, &future_csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let mcp_hist = tool(
        &a,
        &full,
        "get_cycle_history",
        json!({
            "profile": "alex",
            "from": p1_start.to_string(),
            "to": p2_end.to_string()
        }),
    )
    .await?;
    assert_eq!(tool_error(&mcp_hist), None, "{mcp_hist}");
    let data = &mcp_hist["structuredContent"]["data"];
    assert_eq!(data["periods"].as_array().map(Vec::len), Some(1), "{data}");
    assert_eq!(data["periods"][0]["fields"]["start_on"], p1_start.to_string(), "{data}");
    assert_eq!(
        data["period_cycles"],
        json!([]),
        "MCP must not close cycle using period after as_of: {data}"
    );
    Ok(())
}

// Minor 14: get_source routes cycle_entry and cycle_interval through gate::hidden_v2_record_sources,
// hiding an agent correction's source when its ancestor was CGM-gated.
#[tokio::test]
async fn cr7_m14_get_source_gates_cycle_ancestors_through_v2_record_sources() -> R {
    let a = app().await?;
    let csv = "date,flow\n2026-08-01,light\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(doc_id)
    .execute(&a.rt.pool)
    .await?;

    // Agent proposes a correction to the CGM-gated entry, and the owner accepts it: the new version
    // has an `agent_proposal` src_id, while its ancestor is CGM-gated.
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let list = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex"})).await?;
    let row = &list["structuredContent"]["data"]["records"][0];
    let prop = tool(
        &a,
        &full,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": "correct",
            "target": {"id": row["id"], "version": row["version"]},
            "reason": "Synthetic agent edit",
            "fields": {"flow": "medium"}
        }),
    )
    .await?;
    assert_eq!(tool_error(&prop), None, "{prop}");
    let prop_id = prop["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("proposal_id")?;
    let (s, acc) = post(&a, &format!("/review/{prop_id}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{acc}");

    let list2 = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex"})).await?;
    let new_src = list2["structuredContent"]["data"]["records"][0]["src"]
        .as_str()
        .context("src")?
        .to_string();

    // Token without read:wearables must get `unknown` from get_source on the corrected version's src.
    let no_wearables = token(&a, "alex", &["alex"], &["read:wearables"], "full").await?;
    let r = tool(&a, &no_wearables, "get_source", json!({"src_id": new_src})).await?;
    assert_eq!(tool_error(&r).as_deref(), Some("unknown"), "{r}");

    // Control: token WITH read:wearables resolves it.
    let r = tool(&a, &full, "get_source", json!({"src_id": new_src})).await?;
    assert_eq!(tool_error(&r), None, "{r}");
    Ok(())
}

// Minor 15 & 16: derived cycles in get_cycle_history include src (and based_on for multi-source),
// and propose_change cycle_entry pain accepts whole floats like 4.0 while rejecting 4.5.
#[tokio::test]
async fn cr7_m15_m16_mcp_derived_cycle_citations_and_whole_float_pain() -> R {
    let a = app().await?;
    let csv = concat!(
        "record,date,flow,start,end\n",
        "day,2026-08-01,heavy,,\n",
        "day,2026-08-29,heavy,,\n",
        "period,,,2026-08-01,2026-08-04\n",
        "period,,,2026-08-29,2026-09-01\n",
    );
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");

    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let hist = tool(
        &a,
        &full,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2026-08-01", "to": "2026-09-30"}),
    )
    .await?;
    assert_eq!(tool_error(&hist), None, "{hist}");
    let data = &hist["structuredContent"]["data"];
    let pc = &data["period_cycles"][0];
    assert!(pc["src"].as_str().is_some_and(|s| s.starts_with("src_")), "{pc}");
    assert_eq!(pc["based_on"].as_array().map(Vec::len), Some(2), "{pc}");
    let lc = &data["logged_cycles"][0];
    assert!(lc["src"].as_str().is_some_and(|s| s.starts_with("src_")), "{lc}");

    // pain: 4.0 accepted, 4.5 rejected.
    let ok_pain = tool(
        &a,
        &full,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": "add",
            "fields": {"date": "2026-09-10", "pain": 4.0}
        }),
    )
    .await?;
    assert_eq!(tool_error(&ok_pain), None, "{ok_pain}");
    let bad_pain = tool(
        &a,
        &full,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": "add",
            "fields": {"date": "2026-09-11", "pain": 4.5}
        }),
    )
    .await?;
    assert_eq!(tool_error(&bad_pain).as_deref(), Some("bad_input"), "{bad_pain}");
    Ok(())
}

#[tokio::test]
async fn idle_reader_does_not_hide_fresh_write() -> R {
    let a = app().await?;
    // Hold an unrelated read-only transaction open (xact_start set, backend_xid NULL).
    let mut reader = a.rt.pool.begin().await?;
    let _: i32 = sqlx::query_scalar("select 1").fetch_one(&mut *reader).await?;

    // Write a fresh cycle day via REST while the idle reader is open.
    let (s, created) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-15", "flow": "medium"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().context("created id")?;

    // A fresh MCP list_cycle_entries call must see the committed write immediately.
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let list = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex"})).await?;
    assert_eq!(tool_error(&list), None, "{list}");
    let records = list["structuredContent"]["data"]["records"].to_string();
    assert!(
        records.contains(id),
        "idle reader transaction hid fresh write {id}: {records}"
    );
    drop(reader);
    Ok(())
}

#[tokio::test]
async fn rest_interval_overlap_and_import_preview_hide_hidden_period() -> R {
    let a = app().await?;
    let csv = "record,start,end\nperiod,2026-08-01,2026-08-05\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(doc_id)
    .execute(&a.rt.pool)
    .await?;

    let (s, all) = req(&a, "alex", Method::GET, "/profiles/alex/cycle/intervals", None).await?;
    assert_eq!(s, StatusCode::OK, "{all}");
    let hidden_id = all["items"][0]["id"].as_str().context("hidden id")?.to_string();

    let (s, vis) = post(
        &a,
        "/profiles/alex/cycle/intervals",
        json!({"start_on": "2026-08-10", "end_on": "2026-08-14"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{vis}");
    let vis_id = vis["id"].as_str().context("vis id")?.to_string();

    // Caregiver sam has read:records + read:sensitive, WITHOUT read:wearables.
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;

    // Control: GET /cycle/intervals hides the CGM-gated period.
    let (s, listed) = req(&a, "sam", Method::GET, "/profiles/alex/cycle/intervals", None).await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    let listed_str = listed.to_string();
    assert!(!listed_str.contains(&hidden_id), "{listed}");
    assert!(listed_str.contains(&vis_id), "{listed}");

    // 1. Add interval overlapping hidden period -> 409 without disclosing hidden dates or id.
    let (s, add_err) = post_as(
        &a,
        "sam",
        "/profiles/alex/cycle/intervals",
        json!({"start_on": "2026-08-03", "end_on": "2026-08-07"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CONFLICT, "{add_err}");
    let add_str = add_err.to_string();
    assert!(
        !add_str.contains("2026-08-01") && !add_str.contains("2026-08-05") && !add_str.contains(&hidden_id),
        "REST add_interval disclosed hidden period: {add_str}"
    );

    // 2. Correct visible interval to overlap hidden period -> 409 without disclosing hidden dates or id.
    let (s, corr_err) = post_as(
        &a,
        "sam",
        &format!("/profiles/alex/cycle/intervals/{vis_id}/correct"),
        json!({"start_on": "2026-08-03", "end_on": "2026-08-07", "reason": "Move period"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CONFLICT, "{corr_err}");
    let corr_str = corr_err.to_string();
    assert!(
        !corr_str.contains("2026-08-01") && !corr_str.contains("2026-08-05") && !corr_str.contains(&hidden_id),
        "REST correct_interval disclosed hidden period: {corr_str}"
    );

    // 3. Import preview overlapping hidden period -> refuses row without disclosing hidden dates or id.
    let (s, prev) = post_as(
        &a,
        "sam",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": "record,start,end\nperiod,2026-08-03,2026-08-07\n"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{prev}");
    let prev_str = prev.to_string();
    assert!(
        !prev_str.contains("2026-08-01") && !prev_str.contains("2026-08-05") && !prev_str.contains(&hidden_id),
        "REST import preview disclosed hidden period: {prev_str}"
    );
    assert_eq!(prev["rows"][0]["action"].as_str(), Some("invalid"), "{prev}");
    assert!(prev["rows"][0]["existing"].is_null(), "{prev}");
    Ok(())
}

#[tokio::test]
async fn logged_cycle_cites_sources_beyond_shown_entries() -> R {
    let a = app().await?;
    let mut srcs = Vec::new();
    for (date, flow) in [
        ("2026-08-01", "heavy"),
        ("2026-08-02", "medium"),
        ("2026-08-03", "light"),
        ("2026-08-04", "light"),
    ] {
        let (s, row) = post(&a, "/profiles/alex/cycle", json!({"date": date, "flow": flow})).await?;
        assert_eq!(s, StatusCode::CREATED, "{row}");
        srcs.push(row["src"].as_str().context("src")?.to_string());
    }

    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let hist = tool(
        &a,
        &full,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2026-08-01", "to": "2026-08-31"}),
    )
    .await?;
    assert_eq!(tool_error(&hist), None, "{hist}");
    let lc = &hist["structuredContent"]["data"]["logged_cycles"][0];
    assert_eq!(lc["entry_ids"].as_array().map(Vec::len), Some(3), "{lc}");
    assert_eq!(lc["entry_ids_more"].as_u64(), Some(1), "{lc}");
    let based_on: Vec<&str> = lc["based_on"]
        .as_array()
        .context("based_on")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        based_on.contains(&srcs[3].as_str()),
        "logged_cycle based_on missed 4th day's source {}: {lc}",
        srcs[3]
    );
    Ok(())
}

#[tokio::test]
async fn reviewer_cannot_accept_proposal_after_cgm_link_added() -> R {
    let a = app().await?;
    let (s, day_res) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-01", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{day_res}");
    let (s, per_res) = post(
        &a,
        "/profiles/alex/cycle/intervals",
        json!({"start_on": "2026-08-01", "end_on": "2026-08-04"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{per_res}");

    // Propose corrections BEFORE any CGM corroborating link exists.
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let list = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex"})).await?;
    let e_row = &list["structuredContent"]["data"]["records"][0];
    let prop_entry = tool(
        &a,
        &full,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": "correct",
            "target": {"id": e_row["id"], "version": e_row["version"]},
            "reason": "Synthetic entry correction",
            "fields": {"flow": "medium"}
        }),
    )
    .await?;
    assert_eq!(tool_error(&prop_entry), None, "{prop_entry}");
    let entry_prop_id = prop_entry["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("entry proposal_id")?
        .to_string();

    let hist = tool(
        &a,
        &full,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2026-08-01", "to": "2026-08-31"}),
    )
    .await?;
    let p_row = &hist["structuredContent"]["data"]["periods"][0];
    let prop_period = tool(
        &a,
        &full,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_interval",
            "op": "correct",
            "target": {"id": p_row["id"], "version": p_row["version"]},
            "reason": "Synthetic period correction",
            "fields": {"end_on": "2026-08-05"}
        }),
    )
    .await?;
    assert_eq!(tool_error(&prop_period), None, "{prop_period}");
    let period_prop_id = prop_period["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("period proposal_id")?
        .to_string();

    // Now add a CGM-gated corroborating link to both targets BEFORE accept.
    let csv = "record,date,flow,start,end\nday,2026-08-01,light,,\nperiod,,,2026-08-01,2026-08-04\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(doc_id)
    .execute(&a.rt.pool)
    .await?;

    // Reviewer sam has caregiver role + read:records + read:sensitive, WITHOUT read:wearables.
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;
    for prop_id in [&entry_prop_id, &period_prop_id] {
        let (s, get_body) = req(&a, "sam", Method::GET, &format!("/review/{prop_id}"), None).await?;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "reviewer without read:wearables must not see proposal after CGM link added: {s} {get_body}"
        );
        let (s, acc_body) = req(
            &a,
            "sam",
            Method::POST,
            &format!("/review/{prop_id}/accept"),
            Some(json!({})),
        )
        .await?;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "reviewer without read:wearables must be refused without leaking on accept: {s} {acc_body}"
        );
    }

    // Control: granting read:wearables allows sam to accept both.
    set_grant(
        &a,
        "sam",
        "alex",
        "caregiver",
        &["read:records", "read:sensitive", "read:wearables"],
    )
    .await?;
    for prop_id in [&entry_prop_id, &period_prop_id] {
        let (s, body) = req(
            &a,
            "sam",
            Method::POST,
            &format!("/review/{prop_id}/accept"),
            Some(json!({})),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{prop_id}: {body}");
    }
    Ok(())
}

#[tokio::test]
async fn unrelated_writer_xid_does_not_hide_fresh_cycle_write() -> R {
    let a = app().await?;
    // Hold an unrelated write transaction open with an XID (no cycle advisory lock).
    let mut writer = a.rt.pool.begin().await?;
    sqlx::query("select pg_current_xact_id()").execute(&mut *writer).await?;

    // Write a fresh cycle day via REST while the unrelated writer holds its XID.
    let (s, created) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-15", "flow": "medium"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().context("created id")?;

    // A fresh MCP list_cycle_entries call must see the committed cycle write immediately.
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let list = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex"})).await?;
    assert_eq!(tool_error(&list), None, "{list}");
    let records = list["structuredContent"]["data"]["records"].to_string();
    assert!(
        records.contains(id),
        "unrelated open writer with XID hid fresh cycle write {id}: {records}"
    );
    drop(writer);
    Ok(())
}

#[tokio::test]
async fn import_preview_audit_redacts_hidden_period_id() -> R {
    let a = app().await?;
    let csv = "record,start,end\nperiod,2026-08-01,2026-08-05\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(doc_id)
    .execute(&a.rt.pool)
    .await?;

    let (s, all) = req(&a, "alex", Method::GET, "/profiles/alex/cycle/intervals", None).await?;
    assert_eq!(s, StatusCode::OK, "{all}");
    let hidden_id = all["items"][0]["id"].as_str().context("hidden id")?.to_string();

    // Caregiver sam has read:records + read:sensitive, WITHOUT read:wearables.
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;

    // Preview a CSV overlapping the hidden period.
    let (s, prev) = post_as(
        &a,
        "sam",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": "record,start,end\nperiod,2026-08-03,2026-08-07\n"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{prev}");

    // Caregiver reads /api/audit: the cycle_import audit row must NOT contain the hidden period ID,
    // and must record only the withheld count.
    let (s, audit_body) = req(&a, "sam", Method::GET, "/audit?profile=alex", None).await?;
    assert_eq!(s, StatusCode::OK, "{audit_body}");
    let audit_str = audit_body.to_string();
    assert!(
        !audit_str.contains(&hidden_id),
        "GET /api/audit disclosed hidden period id {hidden_id}: {audit_str}"
    );
    let items = audit_body["items"].as_array().context("audit items")?;
    let import_row = items
        .iter()
        .find(|row| row["resource_type"].as_str() == Some("cycle_import"))
        .context("cycle_import audit row")?;
    assert_eq!(import_row["withheld"], json!({"hidden": 1}), "{import_row}");
    Ok(())
}

#[tokio::test]
async fn mcp_pagination_hides_cycle_write_from_earlier_open_transaction() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    // Seed two entries so limit=1 returns 2026-08-03 on page 1 and 2026-08-01 on page 2.
    for (date, flow) in [("2026-08-03", "heavy"), ("2026-08-01", "light")] {
        let (s, row) = post(&a, "/profiles/alex/cycle", json!({"date": date, "flow": flow})).await?;
        assert_eq!(s, StatusCode::CREATED, "{row}");
    }

    // Begin a transaction and insert a new cycle entry (2026-08-02, which sorts onto page 2)
    // WITHOUT committing yet. Its recorded_at is stamped BEFORE page 1 runs, while the transaction
    // still holds the per-profile cycle advisory lock.
    let mut tx = a.rt.pool.begin().await?;
    let perm = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let inserted = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 2).context("date")?,
            flow: Some("medium".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(None)),
        "person",
    )
    .await?;

    // Run page 1 of MCP list_cycle_entries while tx is open with its uncommitted insert:
    // committed_cutoff must pull the cutoff back before tx's xact_start (earlier than recorded_at).
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let page1 = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex", "limit": 1})).await?;
    assert_eq!(tool_error(&page1), None, "{page1}");
    let cursor = page1["structuredContent"]["next_cursor"]
        .as_str()
        .context("next_cursor")?
        .to_string();

    // Commit the earlier transaction before page 2 is fetched.
    tx.commit().await?;

    // Page 2 with the cursor must NOT contain the row from the earlier transaction, even though
    // its recorded_at precedes page 1's wall-clock start.
    let page2 = tool(
        &a,
        &full,
        "list_cycle_entries",
        json!({"profile": "alex", "limit": 1, "cursor": cursor}),
    )
    .await?;
    assert_eq!(tool_error(&page2), None, "{page2}");
    let page2_records = page2["structuredContent"]["data"]["records"].to_string();
    assert!(
        !page2_records.contains(&inserted.id.to_string()) && !page2_records.contains("2026-08-02"),
        "page 2 leaked cycle write committed after page 1 cutoff: {page2_records}"
    );
    assert!(
        page2_records.contains("2026-08-01"),
        "page 2 missing older entry: {page2_records}"
    );
    assert!(
        page2["structuredContent"]["next_cursor"].is_null(),
        "page 2 should have no further pages: {page2}"
    );

    // Control: a fresh call without the cursor sees the committed row.
    let fresh = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex"})).await?;
    assert_eq!(tool_error(&fresh), None, "{fresh}");
    assert!(
        fresh["structuredContent"]["data"]["records"]
            .to_string()
            .contains(&inserted.id.to_string()),
        "fresh call did not see committed row: {fresh}"
    );
    Ok(())
}

#[tokio::test]
async fn cycle_writer_on_other_profile_does_not_hide_fresh_write() -> R {
    let a = app().await?;
    let sam = a.family.profile("sam");

    // Hold an open cycle write transaction on profile X (sam).
    let mut writer = a.rt.pool.begin().await?;
    let sam_perm = effective_permission(
        &mut writer,
        &Principal::session(a.family.user("sam"), a.family.household_id),
        sam,
    )
    .await?;
    let _in_flight = ownhealth_core::private_records::add_cycle_entry(
        &mut writer,
        &sam_perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: sam,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 14).context("date")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(None)),
        "person",
    )
    .await?;

    // Commit a fresh cycle write on profile Y (alex) while sam's writer transaction stays open.
    let (s, created) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-15", "flow": "medium"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().context("created id")?;

    // MCP list_cycle_entries for alex must see alex's committed write immediately.
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let list = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex"})).await?;
    assert_eq!(tool_error(&list), None, "{list}");
    let records = list["structuredContent"]["data"]["records"].to_string();
    assert!(
        records.contains(id),
        "open cycle writer on another profile hid fresh cycle write {id}: {records}"
    );
    drop(writer);
    Ok(())
}

#[tokio::test]
async fn cr_export_csv_uses_own_grant_not_emergency_wearables() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let sam = a.family.user("sam");
    // Ordinary cycle day + CGM-backed cycle period.
    let (s, _) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-10", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED);
    let (s, done) = import(&a, "record,start,end\nperiod,2026-08-01,2026-08-05\n", json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(doc_id)
    .execute(&a.rt.pool)
    .await?;

    // Sam has read:records + read:sensitive on own grant (NO read:wearables),
    // plus an active emergency break-glass grant adding read:wearables.
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;
    sqlx::query(
        "insert into break_glass_request \
         (profile_id, contact_user_id, categories, reason, requested_at, activates_at, owner_feed_at, activated_at, expires_at, status) \
         values ($1, $2, array['read:wearables'], 'Emergency review', now() - interval '2 minutes', \
                 now() - interval '1 minute', now() - interval '1 minute', now() - interval '1 minute', \
                 now() + interval '1 day', 'active')",
    )
    .bind(alex)
    .bind(sam)
    .execute(&a.rt.pool)
    .await?;

    let (s, bytes, _) = raw(&a, "sam", Method::GET, "/profiles/alex/cycle/export", None).await?;
    assert_eq!(s, StatusCode::OK);
    let text = String::from_utf8(bytes)?;
    assert!(
        text.contains("2026-08-10"),
        "ordinary cycle day missing from export: {text}"
    );
    assert!(
        !text.contains("2026-08-01"),
        "emergency read:wearables leaked CGM-backed cycle period into CSV export: {text}"
    );
    Ok(())
}

#[tokio::test]
async fn cr_import_does_not_mark_new_item_id_unchanged_from_file_hash() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = "date,flow,item_id\n2026-08-12,medium,tracker-42\n";
    let parsed = ownhealth_core::cycle_csv::parse_csv(csv.as_bytes())?;
    let mut tx = a.rt.pool.begin().await?;
    let doc_id: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, filename, mime, size_bytes, blob_sha256, doc_type, status) \
         values ($1, $2, 'cycle.csv', 'text/csv', $3, decode($4, 'hex'), 'cycle', 'active') returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .bind(csv.len() as i64)
    .bind(&parsed.sha256)
    .fetch_one(&mut *tx)
    .await?;
    let perm = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    // Record was originally created from the same file hash under line:99 (NOT item:tracker-42).
    let src = ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
        profile_id: Some(alex),
        document_id: Some(doc_id),
        import_ref: Some("line:99".into()),
        ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
    });
    ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 12).context("date")?,
            flow: Some("medium".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &src,
        "person",
    )
    .await?;
    let plan = ownhealth_core::cycle_csv::plan_import(&mut tx, &perm, &parsed).await?;
    tx.commit().await?;
    assert_eq!(plan.rows.len(), 1);
    assert_eq!(
        plan.rows[0].action,
        ownhealth_core::cycle_csv::Action::Corroborate,
        "row with unrecorded item_id must corroborate, not be marked unchanged by file hash alone: {plan:?}"
    );
    Ok(())
}

#[tokio::test]
async fn cr_rest_correct_and_retract_hide_cgm_backed_cycle_targets() -> R {
    let a = app().await?;
    let csv = "record,date,flow,start,end\nday,2026-08-15,medium,,\nperiod,,,2026-08-01,2026-08-05\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(doc_id)
    .execute(&a.rt.pool)
    .await?;

    let (s, entries) = req(&a, "alex", Method::GET, "/profiles/alex/cycle", None).await?;
    assert_eq!(s, StatusCode::OK, "{entries}");
    let entry_id = entries["items"][0]["id"].as_str().context("entry id")?.to_string();
    let (s, intervals) = req(&a, "alex", Method::GET, "/profiles/alex/cycle/intervals", None).await?;
    assert_eq!(s, StatusCode::OK, "{intervals}");
    let interval_id = intervals["items"][0]["id"].as_str().context("interval id")?.to_string();

    // Caregiver sam has write + read:records + read:sensitive, WITHOUT read:wearables.
    set_grant(
        &a,
        "sam",
        "alex",
        "caregiver",
        &["read:records", "read:sensitive", "write"],
    )
    .await?;

    for (uri, payload) in [
        (
            format!("/profiles/alex/cycle/{entry_id}/correct"),
            json!({"date": "2026-08-15", "flow": "heavy", "reason": "probe"}),
        ),
        (
            format!("/profiles/alex/cycle/{entry_id}/retract"),
            json!({"reason": "probe"}),
        ),
        (
            format!("/profiles/alex/cycle/intervals/{interval_id}/correct"),
            json!({"start_on": "2026-08-01", "end_on": "2026-08-06", "reason": "probe"}),
        ),
        (
            format!("/profiles/alex/cycle/intervals/{interval_id}/retract"),
            json!({"reason": "probe"}),
        ),
    ] {
        let (s, body) = post_as(&a, "sam", &uri, payload).await?;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "REST write {uri} must hide CGM-backed cycle target without read:wearables: {body}"
        );
    }

    // Control: with read:wearables, sam can correct the visible entry and period.
    set_grant(
        &a,
        "sam",
        "alex",
        "caregiver",
        &["read:records", "read:sensitive", "read:wearables", "write"],
    )
    .await?;
    let (s, body) = post_as(
        &a,
        "sam",
        &format!("/profiles/alex/cycle/{entry_id}/correct"),
        json!({"date": "2026-08-15", "flow": "heavy", "reason": "updated"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, body) = post_as(
        &a,
        "sam",
        &format!("/profiles/alex/cycle/intervals/{interval_id}/correct"),
        json!({"start_on": "2026-08-01", "end_on": "2026-08-06", "reason": "updated"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    Ok(())
}

#[tokio::test]
async fn cr_rest_history_excludes_entries_after_as_of() -> R {
    let a = app().await?;
    for (date, flow) in [("2026-09-05", "light"), ("2026-09-15", "heavy")] {
        let (s, row) = post(&a, "/profiles/alex/cycle", json!({"date": date, "flow": flow})).await?;
        assert_eq!(s, StatusCode::CREATED, "{row}");
    }
    let (s, hist) = req(
        &a,
        "alex",
        Method::GET,
        "/profiles/alex/cycle/history?from=2026-09-01&to=2026-09-30&as_of=2026-09-10",
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{hist}");
    let dates: Vec<&str> = hist["entries"]
        .as_array()
        .context("entries")?
        .iter()
        .filter_map(|e| e["date"].as_str())
        .collect();
    assert_eq!(dates, vec!["2026-09-05"], "entries after as_of leaked: {hist}");
    Ok(())
}

#[tokio::test]
async fn cr_gate_propagates_live_cycle_corroboration_to_primary_and_corrected_src() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    // Manual day entry, then corroborated by a CGM-backed cycle CSV.
    let (s, day) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-18", "flow": "medium"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{day}");
    let entry_id: Uuid = day["id"].as_str().context("id")?.parse()?;
    let primary_src = day["src"].as_str().context("src")?.to_string();

    let (s, done) = import(&a, "date,flow\n2026-08-18,medium\n", json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(doc_id)
    .execute(&a.rt.pool)
    .await?;

    // Caregiver sam lacks read:wearables.
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;
    let mut c = a.rt.pool.acquire().await?;
    let sam_perm = effective_permission(
        &mut c,
        &Principal::session(a.family.user("sam"), a.family.household_id),
        alex,
    )
    .await?;
    let hidden =
        ownhealth_mcp::gate::hidden_record_sources(&mut c, &sam_perm, std::slice::from_ref(&primary_src)).await?;
    assert!(
        hidden.contains_key(&primary_src),
        "primary src {primary_src} of CGM-corroborated cycle entry must be hidden by gate: {hidden:?}"
    );

    // An agent_proposal correction inheriting from entry_id must also inherit the hidden corroboration.
    let mut tx = a.rt.pool.begin().await?;
    let prop_src = ownhealth_core::provenance::ensure_src(
        &mut tx,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            kind: "agent_proposal".into(),
            actor_kind: "token".into(),
            profile_id: Some(alex),
            ..ownhealth_core::provenance::SrcIn::manual(None)
        }),
        Some(alex),
    )
    .await?;
    let alex_perm = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let corrected = ownhealth_core::private_records::correct_cycle_entry(
        &mut tx,
        &alex_perm,
        entry_id,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 18).context("date")?,
            flow: Some("heavy".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        None,
        &ownhealth_core::provenance::SrcRef::Id(prop_src.clone()),
        "person",
        "reviewed correction",
    )
    .await?;
    tx.commit().await?;
    let hidden2 =
        ownhealth_mcp::gate::hidden_record_sources(&mut c, &sam_perm, std::slice::from_ref(&corrected.src_id)).await?;
    assert!(
        hidden2.contains_key(&corrected.src_id),
        "corrected src {} must inherit hidden live corroboration from predecessor: {hidden2:?}",
        corrected.src_id
    );
    Ok(())
}

#[tokio::test]
async fn cr_mcp_cycle_tools_decode_legacy_bc_date() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let (s, row) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-20", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{row}");
    let src_id = row["src"].as_str().context("src")?;
    // Simulate a legacy row written before year-0 validation (PostgreSQL stores 0000-12-31 as 0001-12-31 BC).
    sqlx::query(
        "insert into cycle_entry (profile_id, entry_date, flow, src_id, accepted_by, status) \
         values ($1, '0001-12-31 BC'::date, 'light', $2, 'person', 'retracted')",
    )
    .bind(alex)
    .bind(src_id)
    .execute(&a.rt.pool)
    .await?;

    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let list = tool(&a, &full, "list_cycle_entries", json!({"profile": "alex"})).await?;
    assert_eq!(tool_error(&list), None, "list_cycle_entries failed on BC row: {list}");
    assert!(
        list["structuredContent"]["data"]["records"]
            .to_string()
            .contains("2026-08-20")
    );

    let hist = tool(
        &a,
        &full,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2026-08-01", "to": "2026-08-31"}),
    )
    .await?;
    assert_eq!(tool_error(&hist), None, "get_cycle_history failed on BC row: {hist}");
    Ok(())
}

#[tokio::test]
async fn cr_mcp_cycle_history_bounds_derived_cycle_citations() -> R {
    let a = app().await?;
    // Seed 12 consecutive days (each gets its own manual src_id), exceeding CYCLE_CITATIONS_SHOWN (8).
    for day in 1..=12u32 {
        let (s, row) = post(
            &a,
            "/profiles/alex/cycle",
            json!({"date": format!("2026-08-{day:02}"), "flow": "medium"}),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{row}");
    }
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let hist = tool(
        &a,
        &full,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2026-08-01", "to": "2026-08-31"}),
    )
    .await?;
    assert_eq!(tool_error(&hist), None, "{hist}");
    let logged = hist["structuredContent"]["data"]["logged_cycles"]
        .as_array()
        .context("logged_cycles")?;
    assert_eq!(logged.len(), 1, "{hist}");
    let based_on = logged[0]["based_on"].as_array().context("based_on")?;
    assert_eq!(
        based_on.len(),
        ownhealth_mcp::tools::cycle::CYCLE_CITATIONS_SHOWN,
        "based_on must be bounded: {logged:?}"
    );
    assert_eq!(logged[0]["based_on_more"], json!(4), "{logged:?}");
    Ok(())
}

#[tokio::test]
async fn cr_rest_entry_correct_and_retract_serialize_with_import_corroboration() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");

    let (s, e1) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-21", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e1}");
    let entry_correct: Uuid = e1["id"].as_str().context("id")?.parse()?;

    let (s, e2) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-22", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e2}");
    let entry_retract: Uuid = e2["id"].as_str().context("id")?.parse()?;

    // Seed an active CGM-backed cycle document and source to attach during the simulated import.
    let (s, done) = import(&a, "date,flow\n2026-08-25,medium\n", json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let cgm_doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc_id)
    .execute(&a.rt.pool)
    .await?;
    let mut c = a.rt.pool.acquire().await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut c,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc_id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        }),
        Some(alex),
    )
    .await?;
    drop(c);

    // Caregiver sam can write cycle entries but lacks read:wearables.
    set_grant(
        &a,
        "sam",
        "alex",
        "caregiver",
        &["read:records", "read:sensitive", "write"],
    )
    .await?;
    let mut c = a.rt.pool.acquire().await?;
    let sam_cookie = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    drop(c);

    let key = format!(
        "ownhealth:exports:{}:{alex}",
        ownhealth_core::cycle_history::PERIOD_LOCK_KIND
    );

    for (entry_id, uri, payload) in [
        (
            entry_correct,
            format!("/profiles/alex/cycle/{entry_correct}/correct"),
            json!({"date": "2026-08-21", "flow": "heavy", "reason": "race"}),
        ),
        (
            entry_retract,
            format!("/profiles/alex/cycle/{entry_retract}/retract"),
            json!({"reason": "race"}),
        ),
    ] {
        // Hold the import/period lock while adding CGM corroboration inside an open transaction.
        let mut import_tx = a.rt.pool.begin().await?;
        ownhealth_core::cycle_history::lock_profile_periods(&mut import_tx, alex).await?;
        sqlx::query(
            "insert into cycle_source_link (profile_id, entry_id, src_id, linked_at) \
             values ($1, $2, $3, clock_timestamp())",
        )
        .bind(alex)
        .bind(entry_id)
        .bind(&cgm_src)
        .execute(&mut *import_tx)
        .await?;

        let rt = a.rt.clone();
        let cookie = sam_cookie.clone();
        let req_uri = uri.clone();
        let handle = tokio::spawn(async move {
            let request = Request::builder()
                .method(Method::POST)
                .uri(&req_uri)
                .header(header::COOKIE, format!("{COOKIE}={cookie}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))?;
            let res = ownhealth_api::router().with_state(rt).oneshot(request).await?;
            anyhow::Ok(res.status())
        });

        let mut waiting = false;
        for _ in 0..200 {
            if handle.is_finished() {
                break;
            }
            waiting = sqlx::query_scalar(
                "select exists (select 1 from pg_locks l join pg_stat_activity a on a.pid = l.pid \
                 where l.locktype = 'advisory' and not l.granted and a.datname = current_database() \
                 and l.objid = (hashtextextended($1, 0) & 4294967295)::oid)",
            )
            .bind(&key)
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        import_tx.commit().await?;
        let status = handle.await??;
        assert!(
            waiting,
            "{uri} did not wait on the import/period lock before checking visibility"
        );
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{uri} must see the committed CGM corroboration and return 404, got {status}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn cr_import_decides_stale_and_no_write_before_staging_csv() -> R {
    let a = app().await?;
    let csv = "date,flow\n2026-08-26,light\n";
    let (s, done) = import(&a, csv, json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");

    // Preview the same CSV again: valid unchanged confirmation has 0 writes.
    let (s, preview) = post(
        &a,
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "unchanged.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{preview}");
    let fp = preview["fingerprint"].as_str().context("fingerprint")?.to_string();

    // Break the blob store's staging dir so any call to store.stage fails with an I/O error.
    // Restore via a drop guard so even a failed assertion leaves the TempDir clean.
    struct RestoreTmpDir(std::path::PathBuf);
    impl Drop for RestoreTmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::create_dir_all(&self.0);
        }
    }
    let tmp_dir = a.rt.settings.blobs_path().join("tmp");
    if tmp_dir.exists() {
        std::fs::remove_dir_all(&tmp_dir)?;
    }
    std::fs::write(&tmp_dir, b"not-a-directory")?;
    let _restore = RestoreTmpDir(tmp_dir);

    let audits_before = count(
        &a,
        "select count(*) from audit_event where profile_id = $1 and resource_type = 'cycle_import'",
    )
    .await?;
    let docs_before = count(&a, "select count(*) from document where profile_id = $1").await?;

    // 1. Stale confirmation must return 409 stale_preview without touching the spool,
    // adding no cycle_import audit row and no document row.
    let (s_stale, stale_body) = post(
        &a,
        "/profiles/alex/cycle/import",
        json!({
            "csv": csv,
            "filename": "unchanged.csv",
            "fingerprint": "stale-fingerprint",
            "resolutions": {},
        }),
    )
    .await?;
    assert_eq!(
        s_stale,
        StatusCode::CONFLICT,
        "stale confirmation must not fail on staging I/O: {stale_body}"
    );
    assert_eq!(stale_body["detail"]["code"], "stale_preview", "{stale_body}");
    assert_eq!(
        count(
            &a,
            "select count(*) from audit_event where profile_id = $1 and resource_type = 'cycle_import'",
        )
        .await?,
        audits_before,
        "stale confirmation must not add a cycle_import audit row"
    );
    assert_eq!(
        count(&a, "select count(*) from document where profile_id = $1").await?,
        docs_before,
        "stale confirmation must not add a document row"
    );

    // 2. Unchanged / no-write confirmation must return audited 200 OK without touching the spool,
    // adding +1 cycle_import audit row and no document row.
    let (s_noop, noop_body) = post(
        &a,
        "/profiles/alex/cycle/import",
        json!({
            "csv": csv,
            "filename": "unchanged.csv",
            "fingerprint": fp,
            "resolutions": {},
        }),
    )
    .await?;
    assert_eq!(
        s_noop,
        StatusCode::OK,
        "no-write confirmation must return audited 200 without staging: {noop_body}"
    );
    assert!(noop_body["document_id"].is_null(), "{noop_body}");
    assert_eq!(
        count(
            &a,
            "select count(*) from audit_event where profile_id = $1 and resource_type = 'cycle_import'",
        )
        .await?,
        audits_before + 1,
        "no-write confirmation must write exactly one cycle_import audit row"
    );
    assert_eq!(
        count(&a, "select count(*) from document where profile_id = $1").await?,
        docs_before,
        "no-write confirmation must not add a document row"
    );
    Ok(())
}

#[tokio::test]
async fn cr_mcp_entry_correct_and_retract_serialize_with_import_corroboration() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");

    let (s, e1) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-29", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e1}");
    let entry_correct: Uuid = e1["id"].as_str().context("id")?.parse()?;

    let (s, e2) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-30", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e2}");
    let entry_retract: Uuid = e2["id"].as_str().context("id")?.parse()?;

    // Seed an active CGM-backed cycle document and source to attach during the simulated import.
    let (s, done) = import(&a, "date,flow\n2026-08-31,medium\n", json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let cgm_doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc_id)
    .execute(&a.rt.pool)
    .await?;
    let mut c = a.rt.pool.acquire().await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut c,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc_id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        }),
        Some(alex),
    )
    .await?;
    drop(c);

    // Caregiver sam can review cycle changes but lacks read:wearables; alex proposes with full
    // scopes (including read:wearables) so the proposer lookup succeeds and the reviewer gate is
    // what rejects the accept under the lock.
    set_grant(
        &a,
        "sam",
        "alex",
        "caregiver",
        &[
            "read:summary",
            "read:records",
            "read:sensitive",
            "write",
            "write:propose",
        ],
    )
    .await?;
    let alex_tok = token(&a, "alex", &["alex"], &[], "full").await?;
    let list = tool(&a, &alex_tok, "list_cycle_entries", json!({"profile": "alex"})).await?;
    assert_eq!(tool_error(&list), None, "{list}");
    let records = list["structuredContent"]["data"]["records"]
        .as_array()
        .context("records")?;
    let version_of = |id: Uuid| -> anyhow::Result<Value> {
        let id_s = id.to_string();
        let row = records
            .iter()
            .find(|r| r["id"].as_str() == Some(id_s.as_str()))
            .context("entry in list_cycle_entries")?;
        Ok(json!({"id": row["id"], "version": row["version"]}))
    };

    let p_correct = tool(
        &a,
        &alex_tok,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": "correct",
            "target": version_of(entry_correct)?,
            "reason": "race",
            "fields": {"date": "2026-08-29", "flow": "heavy"},
        }),
    )
    .await?;
    assert_eq!(tool_error(&p_correct), None, "{p_correct}");
    let prop_correct = p_correct["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("proposal_id")?
        .to_string();

    let p_retract = tool(
        &a,
        &alex_tok,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": "retract",
            "target": version_of(entry_retract)?,
            "reason": "race",
        }),
    )
    .await?;
    assert_eq!(tool_error(&p_retract), None, "{p_retract}");
    let prop_retract = p_retract["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("proposal_id")?
        .to_string();

    let mut c = a.rt.pool.acquire().await?;
    let sam_cookie = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    drop(c);

    let key = format!(
        "ownhealth:exports:{}:{alex}",
        ownhealth_core::cycle_history::PERIOD_LOCK_KIND
    );

    for (entry_id, proposal_id) in [(entry_correct, prop_correct), (entry_retract, prop_retract)] {
        let mut import_tx = a.rt.pool.begin().await?;
        ownhealth_core::cycle_history::lock_profile_periods(&mut import_tx, alex).await?;
        sqlx::query(
            "insert into cycle_source_link (profile_id, entry_id, src_id, linked_at) \
             values ($1, $2, $3, clock_timestamp())",
        )
        .bind(alex)
        .bind(entry_id)
        .bind(&cgm_src)
        .execute(&mut *import_tx)
        .await?;

        let rt = a.rt.clone();
        let cookie = sam_cookie.clone();
        let req_uri = format!("/review/{proposal_id}/accept");
        let handle = tokio::spawn(async move {
            let request = Request::builder()
                .method(Method::POST)
                .uri(&req_uri)
                .header(header::COOKIE, format!("{COOKIE}={cookie}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))?;
            let res = ownhealth_api::router().with_state(rt).oneshot(request).await?;
            let status = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await?;
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            anyhow::Ok((status, body))
        });

        let mut waiting = false;
        for _ in 0..200 {
            if handle.is_finished() {
                break;
            }
            waiting = sqlx::query_scalar(
                "select exists (select 1 from pg_locks l join pg_stat_activity a on a.pid = l.pid \
                 where l.locktype = 'advisory' and not l.granted and a.datname = current_database() \
                 and l.objid = (hashtextextended($1, 0) & 4294967295)::oid)",
            )
            .bind(&key)
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        import_tx.commit().await?;
        let (status, body) = handle.await??;
        assert!(
            waiting,
            "MCP accept {proposal_id} did not wait on the import/period lock before checking visibility"
        );
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "MCP accept {proposal_id} must return 409 conflict after CGM corroboration commits: {body}"
        );
        assert_eq!(
            body["detail"]["code"], "scope_missing",
            "MCP accept {proposal_id} must return reviewer scope_missing code: {body}"
        );
        let row_status: String = sqlx::query_scalar("select status from cycle_entry where id = $1")
            .bind(entry_id)
            .fetch_one(&a.rt.pool)
            .await?;
        assert_eq!(row_status, "current", "hidden cycle entry {entry_id} was modified");
    }

    // Positive control: a proposal on an entry with no CGM link is accepted (200) and corrects the row.
    let (s, e3) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-08-27", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e3}");
    let entry_ok: Uuid = e3["id"].as_str().context("id")?.parse()?;
    let list_ok = tool(&a, &alex_tok, "list_cycle_entries", json!({"profile": "alex"})).await?;
    assert_eq!(tool_error(&list_ok), None, "{list_ok}");
    let entry_ok_s = entry_ok.to_string();
    let row_ok = list_ok["structuredContent"]["data"]["records"]
        .as_array()
        .context("records")?
        .iter()
        .find(|r| r["id"].as_str() == Some(entry_ok_s.as_str()))
        .context("entry_ok in list_cycle_entries")?;
    let p_ok = tool(
        &a,
        &alex_tok,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": "correct",
            "target": {"id": row_ok["id"], "version": row_ok["version"]},
            "reason": "control",
            "fields": {"date": "2026-08-27", "flow": "heavy"},
        }),
    )
    .await?;
    assert_eq!(tool_error(&p_ok), None, "{p_ok}");
    let prop_ok = p_ok["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("proposal_id")?;
    let (s_ok, ok_body) = post_as(&a, "sam", &format!("/review/{prop_ok}/accept"), json!({})).await?;
    assert_eq!(s_ok, StatusCode::OK, "positive control accept failed: {ok_body}");
    let old_status: String = sqlx::query_scalar("select status from cycle_entry where id = $1")
        .bind(entry_ok)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(old_status, "superseded", "positive control entry was not superseded");
    let new_flow: String = sqlx::query_scalar(
        "select flow from cycle_entry where profile_id = $1 and entry_date = '2026-08-27' and status = 'current'",
    )
    .bind(alex)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(new_flow, "heavy", "positive control correction did not land");
    Ok(())
}

#[tokio::test]
async fn cr_mcp_cycle_add_citing_hidden_source_refused_under_lock() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");

    // Seed a manual cycle entry whose src will be cited in an MCP cycle_entry ADD.
    let (s, base_row) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-07-10", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{base_row}");
    let base_entry_id: Uuid = base_row["id"].as_str().context("id")?.parse()?;
    let base_src = base_row["src"].as_str().context("src")?.to_string();

    // Seed an active CGM-backed cycle document + source.
    let (s, done) = import(&a, "date,flow\n2026-07-12,medium\n", json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let cgm_doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc_id)
    .execute(&a.rt.pool)
    .await?;
    let mut c = a.rt.pool.acquire().await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut c,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc_id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        }),
        Some(alex),
    )
    .await?;
    drop(c);

    // Restricted reviewer sam lacks read:wearables; alex proposes with full scopes.
    set_grant(
        &a,
        "sam",
        "alex",
        "caregiver",
        &[
            "read:summary",
            "read:records",
            "read:sensitive",
            "write",
            "write:propose",
        ],
    )
    .await?;
    let alex_tok = token(&a, "alex", &["alex"], &[], "full").await?;

    let p_add = tool(
        &a,
        &alex_tok,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": "add",
            "reason": "based on prior day",
            "based_on": [base_src],
            "fields": {"date": "2026-07-15", "flow": "medium"},
        }),
    )
    .await?;
    assert_eq!(tool_error(&p_add), None, "{p_add}");
    let proposal_id = p_add["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("proposal_id")?
        .to_string();

    let entries_before = count(&a, "select count(*) from cycle_entry where profile_id = $1").await?;
    let mut c = a.rt.pool.acquire().await?;
    let sam_cookie = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    drop(c);

    // Hold lock_profile_periods while adding CGM corroboration to base_entry_id (making base_src
    // hidden to sam via gate::inherited_sources once committed).
    let key = format!(
        "ownhealth:exports:{}:{alex}",
        ownhealth_core::cycle_history::PERIOD_LOCK_KIND
    );
    let mut import_tx = a.rt.pool.begin().await?;
    ownhealth_core::cycle_history::lock_profile_periods(&mut import_tx, alex).await?;
    sqlx::query(
        "insert into cycle_source_link (profile_id, entry_id, src_id, linked_at) \
         values ($1, $2, $3, clock_timestamp())",
    )
    .bind(alex)
    .bind(base_entry_id)
    .bind(&cgm_src)
    .execute(&mut *import_tx)
    .await?;

    let rt = a.rt.clone();
    let req_uri = format!("/review/{proposal_id}/accept");
    let handle = tokio::spawn(async move {
        let request = Request::builder()
            .method(Method::POST)
            .uri(&req_uri)
            .header(header::COOKIE, format!("{COOKIE}={sam_cookie}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))?;
        let res = ownhealth_api::router().with_state(rt).oneshot(request).await?;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await?;
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        anyhow::Ok((status, body))
    });

    let mut waiting = false;
    for _ in 0..200 {
        if handle.is_finished() {
            break;
        }
        waiting = sqlx::query_scalar(
            "select exists (select 1 from pg_locks l join pg_stat_activity a on a.pid = l.pid \
             where l.locktype = 'advisory' and not l.granted and a.datname = current_database() \
             and l.objid = (hashtextextended($1, 0) & 4294967295)::oid)",
        )
        .bind(&key)
        .fetch_one(&a.rt.pool)
        .await?;
        if waiting {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    import_tx.commit().await?;
    let (status, body) = handle.await??;
    assert!(waiting, "MCP add accept did not wait on lock_profile_periods");
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "MCP add citing a now-hidden source must be refused under lock with 409: {body}"
    );
    assert_eq!(
        body["detail"]["code"], "unknown",
        "MCP add citing a hidden source must return unknown code: {body}"
    );
    assert_eq!(
        count(&a, "select count(*) from cycle_entry where profile_id = $1").await?,
        entries_before,
        "refused MCP cycle_entry add must write nothing"
    );
    Ok(())
}

#[tokio::test]
async fn cr_mcp_cycle_add_refused_when_proposer_loses_source_under_lock() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");

    let (s, base_row) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-07-02", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{base_row}");
    let base_entry_id: Uuid = base_row["id"].as_str().context("id")?.parse()?;
    let base_src = base_row["src"].as_str().context("src")?.to_string();

    let (s, done) = import(&a, "date,flow\n2026-07-04,medium\n", json!({}), None).await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let cgm_doc_id: Uuid = done["document_id"].as_str().context("doc")?.parse()?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc_id)
    .execute(&a.rt.pool)
    .await?;
    let mut c = a.rt.pool.acquire().await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut c,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc_id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        }),
        Some(alex),
    )
    .await?;
    drop(c);

    // Restricted proposer sam lacks read:wearables; full-scope owner alex reviews.
    set_grant(
        &a,
        "sam",
        "alex",
        "caregiver",
        &["read:summary", "read:records", "read:sensitive", "write:propose"],
    )
    .await?;
    let sam_tok = token(&a, "sam", &["alex"], &["read:wearables"], "full").await?;

    let p_add = tool(
        &a,
        &sam_tok,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": "add",
            "reason": "based on prior day",
            "based_on": [base_src],
            "fields": {"date": "2026-07-06", "flow": "medium"},
        }),
    )
    .await?;
    assert_eq!(tool_error(&p_add), None, "{p_add}");
    let proposal_id = p_add["structuredContent"]["data"]["proposal_id"]
        .as_str()
        .context("proposal_id")?
        .to_string();

    let entries_before = count(&a, "select count(*) from cycle_entry where profile_id = $1").await?;
    let mut c = a.rt.pool.acquire().await?;
    let alex_cookie = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    drop(c);

    // Hold lock_profile_periods while adding CGM corroboration to base_entry_id: proposer sam loses
    // sight of base_src once committed, while reviewer alex still sees it.
    let mut import_tx = a.rt.pool.begin().await?;
    let holder = backend_pid(&mut import_tx).await?;
    ownhealth_core::cycle_history::lock_profile_periods(&mut import_tx, alex).await?;
    sqlx::query(
        "insert into cycle_source_link (profile_id, entry_id, src_id, linked_at) \
         values ($1, $2, $3, clock_timestamp())",
    )
    .bind(alex)
    .bind(base_entry_id)
    .bind(&cgm_src)
    .execute(&mut *import_tx)
    .await?;

    let rt = a.rt.clone();
    let req_uri = format!("/review/{proposal_id}/accept");
    let handle = tokio::spawn(async move {
        let request = Request::builder()
            .method(Method::POST)
            .uri(&req_uri)
            .header(header::COOKIE, format!("{COOKIE}={alex_cookie}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))?;
        let res = ownhealth_api::router().with_state(rt).oneshot(request).await?;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await?;
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        anyhow::Ok((status, body))
    });

    let waiting = waits_for_holder(&a.rt.pool, holder, &["advisory"], &handle).await?;
    import_tx.commit().await?;
    let (status, body) = join_with_timeout(handle).await?;
    assert!(waiting, "MCP add accept did not wait on lock_profile_periods");
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "MCP add must be refused with 409 when proposer loses source visibility under lock: {body}"
    );
    assert_eq!(
        body["detail"]["code"], "unknown",
        "MCP add must return unknown code when proposer loses source visibility: {body}"
    );
    assert_eq!(
        count(&a, "select count(*) from cycle_entry where profile_id = $1").await?,
        entries_before,
        "refused MCP cycle_entry add must write nothing"
    );
    Ok(())
}

struct AcceptedCycleAddFixture {
    proposal_cgm: String,
    id_cgm: Uuid,
    proposal_plain: String,
    id_plain: Uuid,
    alex_cookie: String,
    sam_cookie: String,
}

async fn setup_accepted_cycle_add_with_cgm_link(a: &App, record_kind: &str) -> anyhow::Result<AcceptedCycleAddFixture> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let alex = a.family.profile("alex");
    set_grant(
        a,
        "sam",
        "alex",
        "caregiver",
        &[
            "read:summary",
            "read:records",
            "read:sensitive",
            "write",
            "write:propose",
        ],
    )
    .await?;

    let alex_tok = token(a, "alex", &["alex"], &[], "full").await?;
    let mut c = a.rt.pool.acquire().await?;
    let alex_cookie = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    let sam_cookie = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    drop(c);

    let pairs = if record_kind == "cycle_interval" {
        [
            json!({"start_on": "2026-07-10", "end_on": "2026-07-14"}),
            json!({"start_on": "2026-08-08", "end_on": "2026-08-12"}),
        ]
    } else {
        [
            json!({"date": "2026-07-24", "flow": "light"}),
            json!({"date": "2026-07-25", "flow": "medium"}),
        ]
    };

    let mut created = Vec::new();
    for fields in pairs {
        let p = tool(
            a,
            &alex_tok,
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": Uuid::new_v4(),
                "record_kind": record_kind,
                "op": "add",
                "reason": "daily log",
                "fields": fields,
            }),
        )
        .await?;
        assert_eq!(tool_error(&p), None, "{p}");
        let proposal_id = p["structuredContent"]["data"]["proposal_id"]
            .as_str()
            .context("proposal_id")?
            .to_string();
        let (s, acc) = post_as(a, "alex", &format!("/review/{proposal_id}/accept"), json!({})).await?;
        assert_eq!(s, StatusCode::OK, "{acc}");
        let id: Uuid = acc["result_ids"][0].as_str().context("result_id")?.parse()?;
        created.push((proposal_id, id));
    }
    let (proposal_cgm, id_cgm) = created[0].clone();
    let (proposal_plain, id_plain) = created[1].clone();

    let cgm_bytes = format!("cgm-result-id-{record_kind}-{}", Uuid::new_v4());
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), cgm_bytes.as_bytes())?;
    let mut tx = a.rt.pool.begin().await?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-link.csv"),
            doc_type: Some("wearables"),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &sha,
                "text/csv",
                cgm_bytes.len() as i64,
            )
        },
    )
    .await?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut tx,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc.id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        }),
        Some(alex),
    )
    .await?;
    let link_col = if record_kind == "cycle_interval" {
        "interval_id"
    } else {
        "entry_id"
    };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into cycle_source_link (profile_id, {link_col}, src_id, linked_at) \
         values ($1, $2, $3, clock_timestamp())"
    )))
    .bind(alex)
    .bind(id_cgm)
    .bind(&cgm_src)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(AcceptedCycleAddFixture {
        proposal_cgm,
        id_cgm,
        proposal_plain,
        id_plain,
        alex_cookie,
        sam_cookie,
    })
}

async fn get_review_json(a: &App, cookie: &str, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::COOKIE, format!("{COOKIE}={cookie}"))
        .body(Body::empty())?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await?;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok((status, body))
}

#[tokio::test]
async fn cr_accepted_cycle_entry_hides_result_id_in_review_detail() -> R {
    let a = app().await?;
    let f = setup_accepted_cycle_add_with_cgm_link(&a, "cycle_entry").await?;

    let (s, detail_sam) = get_review_json(&a, &f.sam_cookie, &format!("/review/{}", f.proposal_cgm)).await?;
    assert_eq!(s, StatusCode::OK, "{detail_sam}");
    assert_eq!(
        detail_sam["result_ids"],
        json!([]),
        "review detail leaked CGM result_id: {detail_sam}"
    );

    let (s, detail_sam_plain) = get_review_json(&a, &f.sam_cookie, &format!("/review/{}", f.proposal_plain)).await?;
    assert_eq!(s, StatusCode::OK, "{detail_sam_plain}");
    assert_eq!(
        detail_sam_plain["result_ids"],
        json!([f.id_plain]),
        "{detail_sam_plain}"
    );

    let (s, detail_alex) = get_review_json(&a, &f.alex_cookie, &format!("/review/{}", f.proposal_cgm)).await?;
    assert_eq!(s, StatusCode::OK, "{detail_alex}");
    assert_eq!(detail_alex["result_ids"], json!([f.id_cgm]), "{detail_alex}");
    Ok(())
}

#[tokio::test]
async fn cr_accepted_cycle_entry_hides_result_id_in_review_list() -> R {
    let a = app().await?;
    let f = setup_accepted_cycle_add_with_cgm_link(&a, "cycle_entry").await?;

    let (s, list_sam) = get_review_json(&a, &f.sam_cookie, "/review?status=accepted&limit=100").await?;
    assert_eq!(s, StatusCode::OK, "{list_sam}");
    let items_sam = list_sam["items"].as_array().context("items")?;
    let row_cgm = items_sam
        .iter()
        .find(|item| item["id"].as_str() == Some(f.proposal_cgm.as_str()))
        .context("proposal_cgm row in sam list")?;
    assert_eq!(
        row_cgm["result_ids"],
        json!([]),
        "review list leaked CGM result_id: {row_cgm}"
    );
    let row_plain = items_sam
        .iter()
        .find(|item| item["id"].as_str() == Some(f.proposal_plain.as_str()))
        .context("proposal_plain row in sam list")?;
    assert_eq!(row_plain["result_ids"], json!([f.id_plain]), "{row_plain}");

    let (s, list_alex) = get_review_json(&a, &f.alex_cookie, "/review?status=accepted&limit=100").await?;
    assert_eq!(s, StatusCode::OK, "{list_alex}");
    let row_alex = list_alex["items"]
        .as_array()
        .context("items")?
        .iter()
        .find(|item| item["id"].as_str() == Some(f.proposal_cgm.as_str()))
        .context("proposal_cgm row in alex list")?;
    assert_eq!(row_alex["result_ids"], json!([f.id_cgm]), "{row_alex}");
    Ok(())
}

#[tokio::test]
async fn cr_accepted_cycle_entry_hides_result_id_in_accept_replay() -> R {
    let a = app().await?;
    let f = setup_accepted_cycle_add_with_cgm_link(&a, "cycle_entry").await?;

    let (s, replay_sam) = post_as(&a, "sam", &format!("/review/{}/accept", f.proposal_cgm), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{replay_sam}");
    assert_eq!(
        replay_sam["result_ids"],
        json!([]),
        "accept replay leaked CGM result_id: {replay_sam}"
    );

    let (s, replay_sam_plain) = post_as(&a, "sam", &format!("/review/{}/accept", f.proposal_plain), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{replay_sam_plain}");
    assert_eq!(
        replay_sam_plain["result_ids"],
        json!([f.id_plain]),
        "{replay_sam_plain}"
    );

    let (s, replay_alex) = post_as(&a, "alex", &format!("/review/{}/accept", f.proposal_cgm), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{replay_alex}");
    assert_eq!(replay_alex["result_ids"], json!([f.id_cgm]), "{replay_alex}");
    Ok(())
}

#[tokio::test]
async fn cr_accepted_cycle_interval_hides_result_id_after_cgm_link() -> R {
    let a = app().await?;
    let f = setup_accepted_cycle_add_with_cgm_link(&a, "cycle_interval").await?;

    let (s, detail_sam) = get_review_json(&a, &f.sam_cookie, &format!("/review/{}", f.proposal_cgm)).await?;
    assert_eq!(s, StatusCode::OK, "{detail_sam}");
    assert_eq!(
        detail_sam["result_ids"],
        json!([]),
        "cycle_interval review detail leaked CGM result_id: {detail_sam}"
    );

    let (s, list_sam) = get_review_json(&a, &f.sam_cookie, "/review?status=accepted&limit=100").await?;
    assert_eq!(s, StatusCode::OK, "{list_sam}");
    let row_cgm = list_sam["items"]
        .as_array()
        .context("items")?
        .iter()
        .find(|item| item["id"].as_str() == Some(f.proposal_cgm.as_str()))
        .context("proposal_cgm interval row in sam list")?;
    assert_eq!(
        row_cgm["result_ids"],
        json!([]),
        "cycle_interval review list leaked CGM result_id: {row_cgm}"
    );

    let (s, replay_sam) = post_as(&a, "sam", &format!("/review/{}/accept", f.proposal_cgm), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{replay_sam}");
    assert_eq!(
        replay_sam["result_ids"],
        json!([]),
        "cycle_interval accept replay leaked CGM result_id: {replay_sam}"
    );

    let (s, detail_sam_plain) = get_review_json(&a, &f.sam_cookie, &format!("/review/{}", f.proposal_plain)).await?;
    assert_eq!(s, StatusCode::OK, "{detail_sam_plain}");
    assert_eq!(
        detail_sam_plain["result_ids"],
        json!([f.id_plain]),
        "{detail_sam_plain}"
    );

    let (s, detail_alex) = get_review_json(&a, &f.alex_cookie, &format!("/review/{}", f.proposal_cgm)).await?;
    assert_eq!(s, StatusCode::OK, "{detail_alex}");
    assert_eq!(detail_alex["result_ids"], json!([f.id_cgm]), "{detail_alex}");
    Ok(())
}

async fn backend_pid(conn: &mut sqlx::PgConnection) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()").fetch_one(conn).await?)
}

async fn waits_for_holder(
    pool: &sqlx::PgPool,
    holder: i32,
    wait_events: &[&str],
    handle: &tokio::task::JoinHandle<anyhow::Result<(StatusCode, Value)>>,
) -> anyhow::Result<bool> {
    for _ in 0..200 {
        if handle.is_finished() {
            break;
        }
        let waiting: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and wait_event = any($2) and $1 = any(pg_blocking_pids(pid)))",
        )
        .bind(holder)
        .bind(wait_events)
        .fetch_one(pool)
        .await?;
        if waiting {
            return Ok(true);
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    Ok(false)
}

async fn join_with_timeout(
    mut handle: tokio::task::JoinHandle<anyhow::Result<(StatusCode, Value)>>,
) -> anyhow::Result<(StatusCode, Value)> {
    match tokio::time::timeout(std::time::Duration::from_secs(15), &mut handle).await {
        Ok(res) => res?,
        Err(_) => {
            handle.abort();
            anyhow::bail!("spawned request timed out after 15s");
        }
    }
}

#[tokio::test]
async fn cr_missing_and_hidden_cycle_target_both_return_404_on_blank_reason() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");

    // Create a CGM-backed cycle entry and cycle period that sam (without read:wearables) cannot see.
    let cgm_bytes = b"cgm-blank-reason-test";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), cgm_bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-hidden.csv"),
            doc_type: Some("cycle"),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &sha,
                "text/csv",
                cgm_bytes.len() as i64,
            )
        },
    )
    .await?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut tx,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc.id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        }),
        Some(alex),
    )
    .await?;
    tx.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let alex_perm = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let hidden_entry = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &alex_perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 7, 1).context("date")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &ownhealth_core::provenance::SrcRef::Id(cgm_src.clone()),
        "person",
    )
    .await?;
    let hidden_interval = ownhealth_core::cycle_history::add_interval(
        &mut tx,
        &alex_perm,
        &ownhealth_core::cycle_history::CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 7, 1).context("date")?,
            end_on: Some(chrono::NaiveDate::from_ymd_opt(2026, 7, 4).context("date")?),
            start_precision: None,
            end_precision: None,
            classification: None,
            sensitivity: vec![],
        },
        &ownhealth_core::provenance::SrcRef::Id(cgm_src),
        "person",
    )
    .await?;
    tx.commit().await?;

    set_grant(
        &a,
        "sam",
        "alex",
        "caregiver",
        &["read:records", "read:sensitive", "write"],
    )
    .await?;

    let missing_id = Uuid::new_v4();
    // Both missing and hidden targets must return 404 (never 422) when reason is blank.
    for (uri, payload) in [
        (
            format!("/profiles/alex/cycle/{missing_id}/correct"),
            json!({"date": "2026-07-01", "flow": "heavy", "reason": "   "}),
        ),
        (
            format!("/profiles/alex/cycle/{}/correct", hidden_entry.id),
            json!({"date": "2026-07-01", "flow": "heavy", "reason": "   "}),
        ),
        (
            format!("/profiles/alex/cycle/{missing_id}/retract"),
            json!({"reason": ""}),
        ),
        (
            format!("/profiles/alex/cycle/{}/retract", hidden_entry.id),
            json!({"reason": ""}),
        ),
        (
            format!("/profiles/alex/cycle/intervals/{missing_id}/correct"),
            json!({"start_on": "2026-07-01", "end_on": "2026-07-05", "reason": ""}),
        ),
        (
            format!("/profiles/alex/cycle/intervals/{}/correct", hidden_interval.id),
            json!({"start_on": "2026-07-01", "end_on": "2026-07-05", "reason": ""}),
        ),
        (
            format!("/profiles/alex/cycle/intervals/{missing_id}/retract"),
            json!({"reason": ""}),
        ),
        (
            format!("/profiles/alex/cycle/intervals/{}/retract", hidden_interval.id),
            json!({"reason": ""}),
        ),
    ] {
        let (s, body) = post_as(&a, "sam", &uri, payload).await?;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "{uri} must return 404 (not 422) for missing/hidden target on blank reason: {body}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn cr_superseded_cycle_record_withholds_reason_when_successor_is_hidden() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");

    // Create an ordinary visible entry and period first.
    let (s, e_row) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-07-08", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e_row}");
    let entry_id: Uuid = e_row["id"].as_str().context("entry id")?.parse()?;

    let (s, i_row) = post(
        &a,
        "/profiles/alex/cycle/intervals",
        json!({"start_on": "2026-07-08", "end_on": "2026-07-11"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{i_row}");
    let interval_id: Uuid = i_row["id"].as_str().context("interval id")?.parse()?;

    // Supersede both with CGM-backed replacements carrying a secret reason.
    let cgm_bytes = b"cgm-secret-reason-test";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), cgm_bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-succ.csv"),
            doc_type: Some("cycle"),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &sha,
                "text/csv",
                cgm_bytes.len() as i64,
            )
        },
    )
    .await?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut tx,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc.id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        }),
        Some(alex),
    )
    .await?;
    tx.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let alex_perm = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    ownhealth_core::private_records::correct_cycle_entry(
        &mut tx,
        &alex_perm,
        entry_id,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 7, 8).context("date")?,
            flow: Some("heavy".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        None,
        &ownhealth_core::provenance::SrcRef::Id(cgm_src.clone()),
        "person",
        "CGM secret entry reason",
    )
    .await?;
    ownhealth_core::cycle_history::correct_interval(
        &mut tx,
        &alex_perm,
        interval_id,
        &ownhealth_core::cycle_history::CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 7, 8).context("date")?,
            end_on: Some(chrono::NaiveDate::from_ymd_opt(2026, 7, 12).context("date")?),
            start_precision: None,
            end_precision: None,
            classification: None,
            sensitivity: vec![],
        },
        None,
        &ownhealth_core::provenance::SrcRef::Id(cgm_src),
        "person",
        "CGM secret period reason",
    )
    .await?;
    tx.commit().await?;

    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;
    let mut c = a.rt.pool.acquire().await?;
    let sam_cookie = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    let alex_cookie = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    drop(c);

    // Sam (no read:wearables) must not see the hidden successor's correction reason on the predecessor.
    let (s, sam_versions) =
        get_review_json(&a, &sam_cookie, &format!("/profiles/alex/cycle/{entry_id}/versions")).await?;
    assert_eq!(s, StatusCode::OK, "{sam_versions}");
    assert!(
        !sam_versions.to_string().contains("CGM secret entry reason"),
        "entry versions leaked hidden successor reason: {sam_versions}"
    );
    assert_eq!(
        sam_versions["versions"][0]["status_reason"],
        Value::Null,
        "{sam_versions}"
    );

    let (s, sam_interval) = get_review_json(
        &a,
        &sam_cookie,
        &format!("/profiles/alex/cycle/intervals/{interval_id}"),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{sam_interval}");
    assert!(
        !sam_interval.to_string().contains("CGM secret period reason"),
        "interval detail leaked hidden successor reason: {sam_interval}"
    );
    assert_eq!(sam_interval["status_reason"], Value::Null, "{sam_interval}");

    // Alex (with read:wearables) still sees both reasons.
    let (s, alex_versions) =
        get_review_json(&a, &alex_cookie, &format!("/profiles/alex/cycle/{entry_id}/versions")).await?;
    assert_eq!(s, StatusCode::OK, "{alex_versions}");
    assert!(
        alex_versions.to_string().contains("CGM secret entry reason"),
        "{alex_versions}"
    );
    let (s, alex_interval) = get_review_json(
        &a,
        &alex_cookie,
        &format!("/profiles/alex/cycle/intervals/{interval_id}"),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{alex_interval}");
    assert!(
        alex_interval.to_string().contains("CGM secret period reason"),
        "{alex_interval}"
    );
    Ok(())
}

#[tokio::test]
async fn cr_manual_cycle_correction_inherits_predecessor_cgm_restriction() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");

    // Seed a CGM-backed cycle entry and cycle period, plus a standalone manual entry.
    let cgm_bytes = b"cgm-manual-correction-test";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), cgm_bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-base.csv"),
            doc_type: Some("cycle"),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &sha,
                "text/csv",
                cgm_bytes.len() as i64,
            )
        },
    )
    .await?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut tx,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc.id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        }),
        Some(alex),
    )
    .await?;
    tx.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let alex_perm = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let cgm_entry = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &alex_perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 7, 14).context("date")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &ownhealth_core::provenance::SrcRef::Id(cgm_src.clone()),
        "person",
    )
    .await?;
    let cgm_interval = ownhealth_core::cycle_history::add_interval(
        &mut tx,
        &alex_perm,
        &ownhealth_core::cycle_history::CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 7, 14).context("date")?,
            end_on: Some(chrono::NaiveDate::from_ymd_opt(2026, 7, 17).context("date")?),
            start_precision: None,
            end_precision: None,
            classification: None,
            sensitivity: vec![],
        },
        &ownhealth_core::provenance::SrcRef::Id(cgm_src),
        "person",
    )
    .await?;
    tx.commit().await?;

    // Standalone manual entry stays visible to sam.
    let (s, plain_row) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-07-20", "flow": "medium"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{plain_row}");
    let plain_id = plain_row["id"].as_str().context("plain id")?.to_string();

    // Full-scope owner alex corrects both CGM-backed records via REST (creating fileless manual sources).
    let (s, corr_entry) = post(
        &a,
        &format!("/profiles/alex/cycle/{}/correct", cgm_entry.id),
        json!({"date": "2026-07-14", "flow": "heavy", "reason": "manual edit"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{corr_entry}");
    let corr_entry_id = corr_entry["id"].as_str().context("corr entry id")?.to_string();

    let (s, corr_interval) = post(
        &a,
        &format!("/profiles/alex/cycle/intervals/{}/correct", cgm_interval.id),
        json!({"start_on": "2026-07-14", "end_on": "2026-07-18", "reason": "manual period edit"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{corr_interval}");
    let corr_interval_id = corr_interval["id"].as_str().context("corr interval id")?.to_string();

    // Sam (no read:wearables) must not see either manually-corrected CGM record, while still seeing plain_id.
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;
    let mut c = a.rt.pool.acquire().await?;
    let sam_cookie = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    let alex_cookie = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    drop(c);

    let query = "/profiles/alex/cycle/history?from=2026-07-01&to=2026-07-31&as_of=2026-07-31";
    let (s, sam_hist) = get_review_json(&a, &sam_cookie, query).await?;
    assert_eq!(s, StatusCode::OK, "{sam_hist}");
    assert!(
        !sam_hist.to_string().contains(&corr_entry_id),
        "manual correction of CGM entry leaked to reader without read:wearables: {sam_hist}"
    );
    assert!(
        !sam_hist.to_string().contains(&corr_interval_id),
        "manual correction of CGM period leaked to reader without read:wearables: {sam_hist}"
    );
    assert!(
        sam_hist.to_string().contains(&plain_id),
        "standalone manual entry must stay visible: {sam_hist}"
    );

    // Alex (with read:wearables) still sees both corrected records.
    let (s, alex_hist) = get_review_json(&a, &alex_cookie, query).await?;
    assert_eq!(s, StatusCode::OK, "{alex_hist}");
    assert!(alex_hist.to_string().contains(&corr_entry_id), "{alex_hist}");
    assert!(alex_hist.to_string().contains(&corr_interval_id), "{alex_hist}");
    Ok(())
}

#[tokio::test]
async fn cr_mcp_list_cycle_entries_filters_before_gate_and_pages_after_gate() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");

    // Older visible manual entry (2026-07-13).
    let (s, plain) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-07-13", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{plain}");

    // Newer CGM-backed entry (2026-07-14), then manually corrected via REST so its superseded
    // predecessor is filtered out by default lifecycle while the current successor inherits CGM.
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), b"cgm-list-gate-test")?;
    let mut tx = a.rt.pool.begin().await?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-gate.csv"),
            doc_type: Some("wearables"),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", 18)
        },
    )
    .await?;
    sqlx::query(
        "update document set doc_type = 'wearables', flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut tx,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc.id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        }),
        Some(alex),
    )
    .await?;
    tx.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let alex_perm = ownhealth_core::access::effective_permission(
        &mut tx,
        &ownhealth_core::access::Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let cgm_entry = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &alex_perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 7, 14).context("date")?,
            flow: Some("medium".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &ownhealth_core::provenance::SrcRef::Id(cgm_src),
        "person",
    )
    .await?;
    tx.commit().await?;

    let (s, corr) = post(
        &a,
        &format!("/profiles/alex/cycle/{}/correct", cgm_entry.id),
        json!({"date": "2026-07-14", "flow": "heavy", "reason": "manual edit"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{corr}");

    // Discover the MCP handle of the corrected 2026-07-14 entry using alex's full token.
    let full = token(&a, "alex", &["alex"], &[], "full").await?;
    let alex_list = tool(
        &a,
        &full,
        "list_cycle_entries",
        json!({"profile": "alex", "from": "2026-07-01", "to": "2026-07-31"}),
    )
    .await?;
    assert_eq!(tool_error(&alex_list), None, "{alex_list}");
    let corr_handle = alex_list["structuredContent"]["data"]["records"]
        .as_array()
        .context("alex records")?
        .iter()
        .find(|r| r["fields"]["date"] == "2026-07-14")
        .and_then(|r| r["id"].as_str())
        .context("corrected handle")?
        .to_string();

    // Sam (no read:wearables):
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;
    let sam = token(&a, "sam", &["alex"], &[], "full").await?;

    // 1. Direct id lookup with default current lifecycle still enforces supersedes ancestry.
    let by_id = tool(
        &a,
        &sam,
        "list_cycle_entries",
        json!({"profile": "alex", "id": corr_handle, "from": "2026-07-01", "to": "2026-07-31"}),
    )
    .await?;
    assert_eq!(
        tool_error(&by_id).as_deref(),
        Some("unknown"),
        "id lookup of manually corrected CGM entry must still fail closed: {by_id}"
    );

    // 2. limit=1 must return the visible 2026-07-13 entry even though the newer 2026-07-14 entry is hidden.
    let paged = tool(
        &a,
        &sam,
        "list_cycle_entries",
        json!({"profile": "alex", "from": "2026-07-01", "to": "2026-07-31", "limit": 1}),
    )
    .await?;
    assert_eq!(tool_error(&paged), None, "{paged}");
    let recs = paged["structuredContent"]["data"]["records"]
        .as_array()
        .context("sam records")?;
    assert_eq!(
        recs.len(),
        1,
        "hidden newer row must not consume the limit=1 slot: {paged}"
    );
    assert_eq!(recs[0]["fields"]["date"], "2026-07-13", "{paged}");
    Ok(())
}

#[tokio::test]
async fn option_a_same_bytes_ordinary_then_cycle_creates_two_documents() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = "date,flow\n2026-07-28,light\n";

    // File the bytes as an ordinary wearables/CGM document first.
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), csv.as_bytes())?;
    let mut tx = a.rt.pool.begin().await?;
    let ord = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-shared.csv"),
            doc_type: Some("wearables"),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", csv.len() as i64)
        },
    )
    .await?;
    sqlx::query(
        "update document set flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(ord.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // Now import the exact same bytes into Cycle: must succeed and create a second document.
    let (s, preview) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "cgm-shared.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{preview}");
    let fp = preview["fingerprint"].as_str().context("fingerprint")?.to_string();

    let (s, body) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import",
        json!({
            "csv": csv,
            "filename": "cgm-shared.csv",
            "fingerprint": fp,
            "resolutions": {},
        }),
    )
    .await?;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "Cycle import of bytes already filed as wearables must succeed with 201: {body}"
    );
    let cycle_id: Uuid = body["document_id"].as_str().context("document_id")?.parse()?;
    assert_ne!(cycle_id, ord.id, "Cycle import must create its own document row");

    let docs: Vec<(Uuid, Option<String>, String)> = sqlx::query_as(
        "select id, doc_type, status from document where profile_id = $1 and blob_sha256 = decode($2, 'hex') order by doc_type",
    )
    .bind(alex)
    .bind(&sha)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(docs.len(), 2, "expected 2 documents (cycle + wearables): {docs:?}");
    assert_eq!(docs[0], (cycle_id, Some("cycle".into()), "active".into()));
    assert_eq!(docs[1], (ord.id, Some("wearables".into()), "active".into()));

    // A wearables-only grantee still opens the wearables doc and cannot see the cycle doc.
    set_grant(&a, "sam", "alex", "caregiver", &["read:wearables"]).await?;
    let mut c = a.rt.pool.acquire().await?;
    let sam_cookie = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    drop(c);
    let (s, _) = get_review_json(&a, &sam_cookie, &format!("/documents/{}", ord.id)).await?;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = get_review_json(&a, &sam_cookie, &format!("/documents/{cycle_id}")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn option_a_same_bytes_cycle_then_ordinary_creates_two_documents() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{StoredFile, dispatch_classified_upload_in_zone};

    ownhealth_devices::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = concat!(
        "Index,Timestamp (YYYY-MM-DDThh:mm:ss),Event Type,Event Subtype,Patient Info,Device Info,",
        "Source Device ID,Glucose Value (mg/dL),Insulin Value (u),Carb Value (grams),Duration (hh:mm:ss),",
        "Glucose Rate of Change (mg/dL/min),Transmitter Time (Long Integer),Transmitter ID,date,flow\n",
        "1,2026-07-28T10:00:00,EGV,,,,iOS G7,118,,,,,3456000,7Q2RLX,2026-07-28,light\n"
    );

    // Import into Cycle first.
    let (s, preview) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "dual.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{preview}");
    let fp = preview["fingerprint"].as_str().context("fingerprint")?.to_string();
    let (s, done) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import",
        json!({"csv": csv, "filename": "dual.csv", "fingerprint": fp, "resolutions": {}}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let cycle_id: Uuid = done["document_id"].as_str().context("document_id")?.parse()?;

    // Now upload the exact same bytes as a Dexcom Clarity CGM export and run the CGM worker.
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), csv.as_bytes())?;
    let stored = [StoredFile {
        filename: "dual.csv".into(),
        sha256: sha.clone(),
        size: csv.len() as i64,
    }];
    let mut tx = a.rt.pool.begin().await?;
    let dispatched = dispatch_classified_upload_in_zone(
        &mut tx,
        a.family.household_id,
        alex,
        &stored,
        &["dexcom_clarity_csv"],
        Some("Europe/Madrid"),
    )
    .await?;
    tx.commit().await?;
    let job_id = dispatched["items"][0]["job_id"].as_i64().context("job_id")?;

    let kinds = ["import.cgm_csv".to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    let state: String = sqlx::query_scalar("select state from job where id = $1")
        .bind(job_id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(
        state, "done",
        "CGM import job must succeed even after Cycle filed the same bytes"
    );

    let docs: Vec<(Uuid, Option<String>, bool)> = sqlx::query_as(
        "select id, doc_type, flags ? 'cgm_csv' from document \
         where profile_id = $1 and blob_sha256 = decode($2, 'hex') order by doc_type",
    )
    .bind(alex)
    .bind(&sha)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(docs.len(), 2, "expected 2 separate documents: {docs:?}");
    assert_eq!(docs[0], (cycle_id, Some("cycle".into()), false));
    assert_ne!(docs[1].0, cycle_id);
    assert_eq!(docs[1].1.as_deref(), Some("wearables"));
    assert!(docs[1].2, "wearables doc must carry cgm_csv flag");
    Ok(())
}

#[tokio::test]
async fn option_a_reimporting_same_cycle_file_still_dedups_to_one() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = "date,flow\n2026-07-29,medium\n";

    // Also hold an ordinary document with the same bytes so both families coexist.
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), csv.as_bytes())?;
    let mut tx = a.rt.pool.begin().await?;
    let ord = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("ord.csv"),
            doc_type: Some("lab_report"),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", csv.len() as i64)
        },
    )
    .await?;
    tx.commit().await?;

    // First Cycle import creates 1 cycle document.
    let (s, prev1) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "c.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{prev1}");
    let fp1 = prev1["fingerprint"].as_str().context("fp1")?.to_string();
    let (s, done1) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import",
        json!({"csv": csv, "filename": "c.csv", "fingerprint": fp1, "resolutions": {}}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{done1}");
    let cycle_1: Uuid = done1["document_id"].as_str().context("doc1")?.parse()?;
    assert_ne!(cycle_1, ord.id);

    // Edit the stored day so re-importing the same CSV bytes has a replace write.
    let entry_id: Uuid =
        sqlx::query_scalar("select id from cycle_entry where profile_id = $1 and status = 'current' limit 1")
            .bind(alex)
            .fetch_one(&a.rt.pool)
            .await?;
    let (s, _) = post(
        &a,
        &format!("/profiles/alex/cycle/{entry_id}/correct"),
        json!({"date": "2026-07-29", "flow": "heavy", "reason": "tweak"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED);

    let (s, prev2) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "c.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{prev2}");
    let fp2 = prev2["fingerprint"].as_str().context("fp2")?.to_string();
    let line = prev2["rows"][0]["line"].as_u64().context("line")?;
    let (s, done2) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import",
        json!({
            "csv": csv,
            "filename": "c.csv",
            "fingerprint": fp2,
            "resolutions": { line.to_string(): "replace" },
            "reason": "re-import original",
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{done2}");
    let cycle_2: Uuid = done2["document_id"].as_str().context("doc2")?.parse()?;
    assert_eq!(
        cycle_2, cycle_1,
        "re-importing the same cycle file must dedup to 1 cycle document"
    );

    let cycle_count: i64 = sqlx::query_scalar(
        "select count(*) from document where profile_id = $1 and blob_sha256 = decode($2, 'hex') and doc_type = 'cycle'",
    )
    .bind(alex)
    .bind(&sha)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(cycle_count, 1);
    Ok(())
}

#[tokio::test]
async fn option_a_reimporting_same_ordinary_document_still_dedups_to_one() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = "date,flow\n2026-07-30,light\n";

    // File the bytes into Cycle first.
    let (s, prev) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "c.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{prev}");
    let fp = prev["fingerprint"].as_str().context("fp")?.to_string();
    let (s, done) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import",
        json!({"csv": csv, "filename": "c.csv", "fingerprint": fp, "resolutions": {}}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let cycle_id: Uuid = done["document_id"].as_str().context("cycle_id")?.parse()?;

    // Now file the same bytes twice as ordinary documents: first creates, second dedups to 1.
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), csv.as_bytes())?;
    let mut tx = a.rt.pool.begin().await?;
    let ord1 = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("lab1.csv"),
            doc_type: Some("lab_report"),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", csv.len() as i64)
        },
    )
    .await?;
    let ord2 = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("lab2.csv"),
            doc_type: Some("other"),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", csv.len() as i64)
        },
    )
    .await?;
    tx.commit().await?;

    assert!(
        ord1.created,
        "first ordinary filing must create a new document even when cycle doc exists"
    );
    assert_ne!(ord1.id, cycle_id);
    assert!(
        !ord2.created,
        "second ordinary filing must dedup to the existing ordinary document"
    );
    assert_eq!(ord2.id, ord1.id);

    let ord_count: i64 = sqlx::query_scalar(
        "select count(*) from document where profile_id = $1 and blob_sha256 = decode($2, 'hex') and doc_type is distinct from 'cycle'",
    )
    .bind(alex)
    .bind(&sha)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(ord_count, 1);
    Ok(())
}

#[tokio::test]
async fn option_a_moving_ordinary_twin_and_dropping_moved_copy_preserves_cycle_blob() -> R {
    use ownhealth_auth::household::{Dropped, drop_moved_copies};
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{Moved, NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let lucia = a.family.profile("lucia");
    let csv = "date,flow\n2026-07-31,light\n";

    // Create both an ordinary document and a cycle document with the same bytes on alex.
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), csv.as_bytes())?;
    let mut tx = a.rt.pool.begin().await?;
    let ord = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("ord-shared.csv"),
            doc_type: Some("wearables"),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", csv.len() as i64)
        },
    )
    .await?;
    tx.commit().await?;

    let (s, prev) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "cycle-shared.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{prev}");
    let fp = prev["fingerprint"].as_str().context("fp")?.to_string();
    let (s, done) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import",
        json!({"csv": csv, "filename": "cycle-shared.csv", "fingerprint": fp, "resolutions": {}}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let cycle_id: Uuid = done["document_id"].as_str().context("cycle_id")?.parse()?;
    assert_ne!(cycle_id, ord.id);

    // Move the ordinary twin to lucia and run the queued `blobs.drop_moved` job for alex:
    // the blob on alex must survive because the cycle document still holds it.
    let (s, moved_resp) = post_as(
        &a,
        "alex",
        &format!("/documents/{}/assign", ord.id),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{moved_resp}");

    ownhealth_auth::register();
    let kinds = ["blobs.drop_moved".to_string()];
    let ran = ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 10, Some(&kinds)).await?;
    assert_eq!(ran, 1, "expected 1 blobs.drop_moved job to run");
    let drop_state: String =
        sqlx::query_scalar("select state from job where kind = 'blobs.drop_moved' order by id desc limit 1")
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(drop_state, "done", "blobs.drop_moved job must reach state done");

    assert!(
        a.rt.blobs.exists(BlobOwner::Profile(alex), &sha),
        "blob on alex must survive drop_moved while the cycle document still holds it"
    );
    assert!(
        a.rt.blobs.exists(BlobOwner::Profile(lucia), &sha),
        "moved ordinary document's blob must exist on lucia"
    );
    let (ord_profile, cyc_status): (Option<Uuid>, String) = sqlx::query_as(
        "select (select profile_id from document where id = $1), (select status from document where id = $2)",
    )
    .bind(ord.id)
    .bind(cycle_id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(ord_profile, Some(lucia));
    assert_eq!(cyc_status, "active");

    // Now remove the last holder on alex (the cycle document) and run drop_moved_copies:
    // with zero holders left on alex, the blob on alex is unlinked while lucia's copy survives.
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("delete from cycle_source_link where src_id in (select id from src where document_id = $1)")
        .bind(cycle_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("delete from cycle_entry where src_id in (select id from src where document_id = $1)")
        .bind(cycle_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("delete from src where document_id = $1")
        .bind(cycle_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("delete from document where id = $1")
        .bind(cycle_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut conn = a.rt.pool.acquire().await?;
    let dropped = drop_moved_copies(
        &mut conn,
        &a.rt.blobs,
        Moved {
            from: BlobOwner::Profile(alex),
            shas: vec![sha.clone()],
        },
    )
    .await?;
    assert_eq!(
        dropped,
        Dropped::Gone(1),
        "removing the last holder on alex must unlink alex's blob copy"
    );
    assert!(
        !a.rt.blobs.exists(BlobOwner::Profile(alex), &sha),
        "blob on alex must be gone once no document holds it"
    );
    assert!(
        a.rt.blobs.exists(BlobOwner::Profile(lucia), &sha),
        "lucia's ordinary copy must remain untouched"
    );
    Ok(())
}

#[tokio::test]
async fn option_a_migration_1520_replaces_document_profile_blob_without_data_loss() -> R {
    use ownhealth_core::blobs::{BlobOwner, BlobStore};
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::migrate;
    use ownhealth_core::testing::TestDb;

    const PRE_1520_INDEXDEF: &str = "CREATE UNIQUE INDEX document_profile_blob ON public.document USING btree (COALESCE(profile_id, household_id), blob_sha256)";
    const POST_1520_INDEXDEF: &str = "CREATE UNIQUE INDEX document_profile_blob ON public.document USING btree (COALESCE(profile_id, household_id), blob_sha256, ((NOT (doc_type IS DISTINCT FROM 'cycle'::text))))";

    // 1. Build a real pre-1520 database by applying every embedded migration before 1520.
    let db = TestDb::empty().await?;
    let migrations = migrate::embedded()?;
    let before: Vec<_> = migrations.iter().filter(|m| m.version < 1520).cloned().collect();
    migrate::migrate(&db.pool, &before).await?;

    let pre_def: String = sqlx::query_scalar("select pg_get_indexdef('document_profile_blob'::regclass)")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(pre_def, PRE_1520_INDEXDEF);

    // 2. Seed an existing ordinary document on the pre-1520 schema.
    let temp = tempfile::tempdir()?;
    let blobs = BlobStore::new(temp.path())?;
    let mut tx = db.pool.begin().await?;
    let family = ownhealth_core::demo::create_rivera_family(&mut tx, "Pre-1520 upgrade").await?;
    let alex = family.profile("alex");
    let bytes = b"date,flow\n2026-08-01,light\n";
    let sha = blobs.put_bytes(BlobOwner::Profile(alex), bytes)?;
    let existing = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("pre-migration.csv"),
            doc_type: Some("lab_report"),
            ..NewDocument::upload(family.household_id, Some(alex), &sha, "text/csv", bytes.len() as i64)
        },
    )
    .await?;
    tx.commit().await?;

    // 3. Apply the real migration 1520 (and any later migrations) over the populated database.
    migrate::migrate(&db.pool, &migrations).await?;

    let post_def: String = sqlx::query_scalar("select pg_get_indexdef('document_profile_blob'::regclass)")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(post_def, POST_1520_INDEXDEF);

    // 4. Existing document survives with zero data loss, and a cycle document with the same bytes
    // can now coexist alongside it.
    let kept_filename: String = sqlx::query_scalar("select filename from document where id = $1")
        .bind(existing.id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(kept_filename, "pre-migration.csv");

    let mut tx = db.pool.begin().await?;
    let cycle_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("post-migration-cycle.csv"),
            doc_type: Some("cycle"),
            ..NewDocument::upload(family.household_id, Some(alex), &sha, "text/csv", bytes.len() as i64)
        },
    )
    .await?;
    tx.commit().await?;
    assert!(cycle_doc.created);
    assert_ne!(cycle_doc.id, existing.id);
    Ok(())
}

#[tokio::test]
async fn option_a_document_unique_indexes_match_exact_set() -> R {
    let a = app().await?;
    let unique_indexes: Vec<String> = sqlx::query_scalar(
        "select c.relname::text \
         from pg_index i \
         join pg_class c on c.oid = i.indexrelid \
         join pg_class t on t.oid = i.indrelid \
         join pg_namespace n on n.oid = t.relnamespace \
         where n.nspname = current_schema() \
           and t.relname = 'document' \
           and i.indisunique \
         order by c.relname",
    )
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(
        unique_indexes,
        vec![
            "document_id_household_id_key".to_string(),
            "document_pkey".to_string(),
            "document_profile_blob".to_string(),
        ],
        "store_document's targetless ON CONFLICT relies on document_profile_blob being the only non-PK unique index on document"
    );
    Ok(())
}

#[tokio::test]
async fn option_a_retracted_wearables_doc_stays_retracted_and_unleaked_after_cycle_import() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = "date,flow\n2026-08-04,medium\n";

    // Seed and retract a wearables document on alex.
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), csv.as_bytes())?;
    let mut tx = a.rt.pool.begin().await?;
    let wearables = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("retracted-cgm.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", csv.len() as i64)
        },
    )
    .await?;
    sqlx::query(
        "update document set flags = jsonb_set(coalesce(flags, '{}'::jsonb), '{cgm_csv}', 'true'::jsonb) where id = $1",
    )
    .bind(wearables.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let (s, ret) = post_as(
        &a,
        "alex",
        &format!("/documents/{}/retract", wearables.id),
        json!({"reason": "old export"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{ret}");

    // Grant sam caregiver access with cycle read scopes on alex, WITHOUT `read:wearables`.
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;

    let (s, prev) = post_as(
        &a,
        "sam",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "sam-cycle.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{prev}");
    let fp = prev["fingerprint"].as_str().context("fp")?.to_string();
    let (s, done) = post_as(
        &a,
        "sam",
        "/profiles/alex/cycle/import",
        json!({"csv": csv, "filename": "sam-cycle.csv", "fingerprint": fp, "resolutions": {}}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");

    let cycle_id: Uuid = done["document_id"].as_str().context("document_id")?.parse()?;
    assert_ne!(cycle_id, wearables.id);
    assert!(
        !done.to_string().contains(&wearables.id.to_string()),
        "cycle import response must never leak the retracted wearables document id: {done}"
    );

    let (status, doc_type, has_cgm_flag): (String, Option<String>, bool) =
        sqlx::query_as("select status, doc_type, flags ? 'cgm_csv' from document where id = $1")
            .bind(wearables.id)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(status, "retracted");
    assert_eq!(doc_type.as_deref(), Some(WEARABLES_DOC_TYPE));
    assert!(has_cgm_flag);
    Ok(())
}

#[tokio::test]
async fn option_a_queued_cgm_job_before_cycle_import_both_succeed_with_two_documents() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{StoredFile, dispatch_classified_upload_in_zone};

    ownhealth_devices::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = concat!(
        "Index,Timestamp (YYYY-MM-DDThh:mm:ss),Event Type,Event Subtype,Patient Info,Device Info,",
        "Source Device ID,Glucose Value (mg/dL),Insulin Value (u),Carb Value (grams),Duration (hh:mm:ss),",
        "Glucose Rate of Change (mg/dL/min),Transmitter Time (Long Integer),Transmitter ID,date,flow\n",
        "1,2026-08-05T10:00:00,EGV,,,,iOS G7,114,,,,,3456000,7Q2RLX,2026-08-05,light\n"
    );

    // 1. Queue the CGM import job FIRST (leave it queued while Cycle imports the same bytes).
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), csv.as_bytes())?;
    let stored = [StoredFile {
        filename: "queued-dual.csv".into(),
        sha256: sha.clone(),
        size: csv.len() as i64,
    }];
    let mut tx = a.rt.pool.begin().await?;
    let dispatched = dispatch_classified_upload_in_zone(
        &mut tx,
        a.family.household_id,
        alex,
        &stored,
        &["dexcom_clarity_csv"],
        Some("Europe/Madrid"),
    )
    .await?;
    tx.commit().await?;
    let job_id = dispatched["items"][0]["job_id"].as_i64().context("job_id")?;

    // 2. Preview and commit the Cycle import while the CGM job is still queued.
    let (s, prev) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "queued-dual.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{prev}");
    let fp = prev["fingerprint"].as_str().context("fp")?.to_string();
    let (s, done) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import",
        json!({"csv": csv, "filename": "queued-dual.csv", "fingerprint": fp, "resolutions": {}}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let cycle_id: Uuid = done["document_id"].as_str().context("document_id")?.parse()?;

    // 3. Drain the queued CGM job: both succeed and produce 2 separate documents.
    let kinds = ["import.cgm_csv".to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    let state: String = sqlx::query_scalar("select state from job where id = $1")
        .bind(job_id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done", "queued CGM job must succeed after Cycle import");

    let docs: Vec<(Uuid, Option<String>, bool)> = sqlx::query_as(
        "select id, doc_type, flags ? 'cgm_csv' from document \
         where profile_id = $1 and blob_sha256 = decode($2, 'hex') order by doc_type",
    )
    .bind(alex)
    .bind(&sha)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(docs.len(), 2, "expected 2 separate documents: {docs:?}");
    assert_eq!(docs[0], (cycle_id, Some("cycle".into()), false));
    assert_ne!(docs[1].0, cycle_id);
    assert_eq!(docs[1].1.as_deref(), Some("wearables"));
    assert!(docs[1].2);
    Ok(())
}

#[tokio::test]
async fn option_a_wearables_doc_filed_between_preview_and_commit_is_left_untouched() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = "date,flow\n2026-08-06,heavy\n";

    // 1. Preview the Cycle import first.
    let (s, prev) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "cycle-midflight.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{prev}");
    let fp = prev["fingerprint"].as_str().context("fp")?.to_string();

    // 2. File a wearables document with the exact same bytes between preview and commit.
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), csv.as_bytes())?;
    let mut tx = a.rt.pool.begin().await?;
    let wearables = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("midflight-cgm.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", csv.len() as i64)
        },
    )
    .await?;
    sqlx::query(
        "update document set flags = jsonb_set(coalesce(flags, '{}'::jsonb), '{cgm_csv}', 'true'::jsonb) where id = $1",
    )
    .bind(wearables.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // 3. Commit the Cycle import: succeeds with its own cycle document, leaving the wearables doc untouched.
    let (s, done) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import",
        json!({"csv": csv, "filename": "cycle-midflight.csv", "fingerprint": fp, "resolutions": {}}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let cycle_id: Uuid = done["document_id"].as_str().context("document_id")?.parse()?;
    assert_ne!(cycle_id, wearables.id);

    let (status, doc_type, filename, has_cgm_flag): (String, Option<String>, String, bool) =
        sqlx::query_as("select status, doc_type, filename, flags ? 'cgm_csv' from document where id = $1")
            .bind(wearables.id)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(status, "active");
    assert_eq!(doc_type.as_deref(), Some(WEARABLES_DOC_TYPE));
    assert_eq!(filename, "midflight-cgm.csv");
    assert!(has_cgm_flag);
    Ok(())
}

#[tokio::test]
async fn cr_retracting_wearables_doc_supporting_cycle_period_requires_cycle_access() -> R {
    use ownhealth_core::access::{Principal, lock_own_permission};
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::cycle_history::{CycleIntervalIn, add_interval};
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let alex = a.family.profile("alex");

    // 1. Seed an ordinary wearables document that is the last live support of a current Cycle
    // period, plus an unrelated ordinary wearables document that supports no Cycle record.
    let linked_bytes = b"date,glucose\n2026-08-14,110\n";
    let linked_sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), linked_bytes)?;
    let unrelated_bytes = b"date,glucose\n2026-08-15,105\n";
    let unrelated_sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), unrelated_bytes)?;

    let mut tx = a.rt.pool.begin().await?;
    let linked_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-backing-period.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &linked_sha,
                "text/csv",
                linked_bytes.len() as i64,
            )
        },
    )
    .await?;
    let unrelated_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-unrelated.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &unrelated_sha,
                "text/csv",
                unrelated_bytes.len() as i64,
            )
        },
    )
    .await?;
    tx.commit().await?;

    // Separate transaction so `add_interval` takes `cycle_periods` without holding `create_document`'s blob claim.
    let mut tx = a.rt.pool.begin().await?;
    let perm = lock_own_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let period = add_interval(
        &mut tx,
        &perm,
        &CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 14).context("start")?,
            end_on: Some(chrono::NaiveDate::from_ymd_opt(2026, 8, 18).context("end")?),
            start_precision: Some("day".into()),
            end_precision: Some("day".into()),
            classification: Some("recorded".into()),
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn {
            document_id: Some(linked_doc.id),
            profile_id: Some(alex),
            ..SrcIn::manual(Some(a.family.user("alex")))
        }),
        "person",
    )
    .await?;
    tx.commit().await?;

    // 2. Grant sam caregiver write + `read:wearables`, WITHOUT Cycle access (`read:records`/`read:sensitive`).
    set_grant(&a, "sam", "alex", "caregiver", &["read:wearables"]).await?;

    // (a) Retracting the wearables doc that is the last live support of a Cycle period is refused,
    // leaks no period id, and leaves both the period and the document untouched.
    let (s, body) = post_as(
        &a,
        "sam",
        &format!("/documents/{}/retract", linked_doc.id),
        json!({"reason": "remove wearables file"}),
    )
    .await?;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "caller without cycle access must not retract a document that withdraws a cycle period: {body}"
    );
    assert_eq!(
        body["detail"]["code"], "insufficient_scope",
        "retract refusal must carry insufficient_scope code: {body}"
    );
    assert_eq!(
        body["detail"]["message"], "This document cannot be retracted with your current access.",
        "retract refusal must name retracting: {body}"
    );
    assert!(
        !body.to_string().contains(&period.id.to_string()),
        "refusal must not leak the affected cycle period id: {body}"
    );
    let (doc_status, period_status): (String, String) = sqlx::query_as(
        "select (select status from document where id = $1), (select status from cycle_interval where id = $2)",
    )
    .bind(linked_doc.id)
    .bind(period.id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(doc_status, "active");
    assert_eq!(period_status, "current");

    // (b) The same caller (still without Cycle access) CAN retract an unrelated wearables document.
    let (s, ok_body) = post_as(
        &a,
        "sam",
        &format!("/documents/{}/retract", unrelated_doc.id),
        json!({"reason": "remove unrelated file"}),
    )
    .await?;
    assert_eq!(
        s,
        StatusCode::OK,
        "unrelated document withdrawal must not depend on cycle access: {ok_body}"
    );

    // (c) With Cycle access added, retracting `linked_doc` is allowed and withdraws the period.
    set_grant(
        &a,
        "sam",
        "alex",
        "caregiver",
        &["read:wearables", "read:records", "read:sensitive"],
    )
    .await?;
    let (s, allowed_body) = post_as(
        &a,
        "sam",
        &format!("/documents/{}/retract", linked_doc.id),
        json!({"reason": "remove with cycle access"}),
    )
    .await?;
    assert_eq!(
        s,
        StatusCode::OK,
        "caller with cycle access must be allowed to retract the document: {allowed_body}"
    );
    let (doc_status, period_status): (String, String) = sqlx::query_as(
        "select (select status from document where id = $1), (select status from cycle_interval where id = $2)",
    )
    .bind(linked_doc.id)
    .bind(period.id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(doc_status, "retracted");
    assert_eq!(period_status, "retracted");
    Ok(())
}

#[tokio::test]
async fn option_a_retracting_one_family_leaves_other_active_and_reupload_reactivates_only_ordinary() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let csv = "date,flow\n2026-08-18,light\n";

    // Create both an ordinary document and a cycle document with the same bytes on alex.
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), csv.as_bytes())?;
    let mut tx = a.rt.pool.begin().await?;
    let ord = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("ord-retract-indep.csv"),
            doc_type: Some("wearables"),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", csv.len() as i64)
        },
    )
    .await?;
    tx.commit().await?;

    let (s, prev) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import/preview",
        json!({"csv": csv, "filename": "cycle-retract-indep.csv"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{prev}");
    let fp = prev["fingerprint"].as_str().context("fp")?.to_string();
    let (s, done) = post_as(
        &a,
        "alex",
        "/profiles/alex/cycle/import",
        json!({"csv": csv, "filename": "cycle-retract-indep.csv", "fingerprint": fp, "resolutions": {}}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    let cycle_id: Uuid = done["document_id"].as_str().context("cycle_id")?.parse()?;
    assert_ne!(cycle_id, ord.id);

    // Retracting the ordinary copy leaves the cycle copy active.
    let (s, ret_ord) = post_as(
        &a,
        "alex",
        &format!("/documents/{}/retract", ord.id),
        json!({"reason": "remove ordinary copy"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{ret_ord}");

    let (ord_status, cyc_status): (String, String) = sqlx::query_as(
        "select (select status from document where id = $1), (select status from document where id = $2)",
    )
    .bind(ord.id)
    .bind(cycle_id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(ord_status, "retracted");
    assert_eq!(cyc_status, "active");

    // Retracting the cycle copy leaves both retracted; re-uploading the ordinary copy reactivates
    // ONLY the ordinary copy while the cycle copy stays retracted.
    let (s, ret_cyc) = post_as(
        &a,
        "alex",
        &format!("/documents/{cycle_id}/retract"),
        json!({"reason": "remove cycle copy"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{ret_cyc}");

    let mut tx = a.rt.pool.begin().await?;
    let restored = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("ord-retract-indep.csv"),
            doc_type: Some("wearables"),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", csv.len() as i64)
        },
    )
    .await?;
    tx.commit().await?;
    assert_eq!(restored.id, ord.id);
    assert!(restored.reactivated);

    let (ord_status, cyc_status): (String, String) = sqlx::query_as(
        "select (select status from document where id = $1), (select status from document where id = $2)",
    )
    .bind(ord.id)
    .bind(cycle_id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(ord_status, "active");
    assert_eq!(cyc_status, "retracted");
    Ok(())
}

#[tokio::test]
async fn cr_moving_wearables_doc_supporting_cycle_period_requires_cycle_access() -> R {
    use ownhealth_core::access::{Principal, lock_own_permission};
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::cycle_history::{CycleIntervalIn, add_interval};
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let alex = a.family.profile("alex");

    let linked_bytes = b"date,glucose\n2026-08-19,112\n";
    let linked_sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), linked_bytes)?;

    let mut tx = a.rt.pool.begin().await?;
    let linked_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-move-backing-period.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &linked_sha,
                "text/csv",
                linked_bytes.len() as i64,
            )
        },
    )
    .await?;
    tx.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let perm = lock_own_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let period = add_interval(
        &mut tx,
        &perm,
        &CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 19).context("start")?,
            end_on: Some(chrono::NaiveDate::from_ymd_opt(2026, 8, 22).context("end")?),
            start_precision: Some("day".into()),
            end_precision: Some("day".into()),
            classification: Some("recorded".into()),
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn {
            document_id: Some(linked_doc.id),
            profile_id: Some(alex),
            ..SrcIn::manual(Some(a.family.user("alex")))
        }),
        "person",
    )
    .await?;
    tx.commit().await?;

    // Grant sam caregiver (import authority) + `read:wearables` on both profiles, WITHOUT Cycle access.
    set_grant(&a, "sam", "alex", "caregiver", &["read:wearables"]).await?;
    set_grant(&a, "sam", "lucia", "caregiver", &["read:wearables"]).await?;

    let (s, body) = post_as(
        &a,
        "sam",
        &format!("/documents/{}/assign", linked_doc.id),
        json!({"profile": "lucia"}),
    )
    .await?;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "caller without cycle access must not move a document that withdraws a cycle period: {body}"
    );
    assert_eq!(
        body["detail"]["code"], "insufficient_scope",
        "move refusal must carry insufficient_scope code: {body}"
    );
    assert_eq!(
        body["detail"]["message"], "This document cannot be moved with your current access.",
        "move refusal must name moving, not retracting: {body}"
    );
    assert!(
        !body.to_string().contains(&period.id.to_string()),
        "move refusal must not leak the affected cycle period id: {body}"
    );
    let (doc_profile, period_status): (Option<Uuid>, String) = sqlx::query_as(
        "select (select profile_id from document where id = $1), (select status from cycle_interval where id = $2)",
    )
    .bind(linked_doc.id)
    .bind(period.id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(doc_profile, Some(alex));
    assert_eq!(period_status, "current");
    Ok(())
}

/// A CSV of Alex's that no import reads, and a period saved from it: their ids. The period also has a source of its own
/// that is no file when `typed` says so.
async fn period_saved_from_a_file(a: &App, typed: bool) -> anyhow::Result<(Uuid, Uuid)> {
    use ownhealth_core::access::lock_own_permission;
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::cycle_history::{CycleIntervalIn, add_interval};
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};
    use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};

    let (alex, user) = (a.family.profile("alex"), a.family.user("alex"));
    let bytes = b"date,glucose\n2026-08-19,112\n";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("saved-period.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", bytes.len() as i64)
        },
    )
    .await?
    .id;
    // the file's lock comes after the profile's, so the profile is locked in a transaction of its own
    tx.commit().await?;
    let mut tx = a.rt.pool.begin().await?;
    let perm = lock_own_permission(&mut tx, &Principal::session(user, a.family.household_id), alex).await?;
    let source = SrcIn {
        document_id: Some(doc),
        profile_id: Some(alex),
        ..SrcIn::manual(Some(user))
    };
    let period = add_interval(
        &mut tx,
        &perm,
        &CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 19).context("start")?,
            end_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 22),
            start_precision: Some("day".into()),
            end_precision: Some("day".into()),
            classification: Some("recorded".into()),
            sensitivity: vec![],
        },
        &SrcRef::New(source),
        "person",
    )
    .await?
    .id;
    if typed {
        let own = SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(user))
        };
        let own = create_src(&mut tx, &own).await?;
        sqlx::query("insert into cycle_source_link (profile_id, interval_id, src_id) values ($1, $2, $3)")
            .bind(alex)
            .bind(period)
            .bind(&own)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok((doc, period))
}

/// Whose the file is, and the status of the period.
async fn file_and_period(a: &App, doc: Uuid, period: Uuid) -> anyhow::Result<(Option<Uuid>, String)> {
    Ok(sqlx::query_as(
        "select (select profile_id from document where id = $1), (select status from cycle_interval where id = $2)",
    )
    .bind(doc)
    .bind(period)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// Alex sees the period, so the answer says that the move would lose something that was saved from the file.
#[tokio::test]
async fn moving_a_file_with_a_saved_period_tells_a_person_with_cycle_access_why_it_stays() -> R {
    let a = app().await?;
    let (doc, period) = period_saved_from_a_file(&a, false).await?;
    let uri = format!("/documents/{doc}/assign");
    let (s, body) = post_as(&a, "alex", &uri, json!({"profile": "lucia"})).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("saved from this file"), "{body}");
    let left = file_and_period(&a, doc, period).await?;
    assert_eq!(left, (Some(a.family.profile("alex")), "current".to_string()));
    Ok(())
}

/// The period has another source, so the move takes nothing from it. The file moves for Sam, who has no Cycle access,
/// and nothing tells Sam of the period.
#[tokio::test]
async fn a_saved_period_with_another_source_does_not_hold_its_file() -> R {
    let a = app().await?;
    let (doc, period) = period_saved_from_a_file(&a, true).await?;
    for profile in ["alex", "lucia"] {
        set_grant(&a, "sam", profile, "caregiver", &["read:wearables"]).await?;
    }
    let uri = format!("/documents/{doc}/assign");
    let (s, body) = post_as(&a, "sam", &uri, json!({"profile": "lucia"})).await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let left = file_and_period(&a, doc, period).await?;
    assert_eq!(left, (Some(a.family.profile("lucia")), "current".to_string()));
    Ok(())
}

#[tokio::test]
async fn cr_review_accept_moving_wearables_doc_supporting_cycle_period_requires_cycle_access() -> R {
    use ownhealth_core::access::{Principal, lock_own_permission};
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::cycle_history::{CycleIntervalIn, add_interval};
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::review::{ReviewItemIn, create_item};

    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let lucia = a.family.profile("lucia");

    let linked_bytes = b"date,glucose\n2026-08-25,109\n";
    let linked_sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), linked_bytes)?;

    let mut tx = a.rt.pool.begin().await?;
    let linked_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-review-move-backing-period.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &linked_sha,
                "text/csv",
                linked_bytes.len() as i64,
            )
        },
    )
    .await?;
    tx.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let perm = lock_own_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    let period = add_interval(
        &mut tx,
        &perm,
        &CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 25).context("start")?,
            end_on: Some(chrono::NaiveDate::from_ymd_opt(2026, 8, 28).context("end")?),
            start_precision: Some("day".into()),
            end_precision: Some("day".into()),
            classification: Some("recorded".into()),
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn {
            document_id: Some(linked_doc.id),
            profile_id: Some(alex),
            ..SrcIn::manual(Some(a.family.user("alex")))
        }),
        "person",
    )
    .await?;
    let review_item_id = create_item(
        &mut tx,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(alex),
            document_id: Some(linked_doc.id),
            kind: "document_identity".into(),
            payload: json!({"suggested_profile_id": lucia}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    tx.commit().await?;

    // Grant sam caregiver (import authority) + `read:wearables` on both profiles, WITHOUT Cycle access.
    set_grant(&a, "sam", "alex", "caregiver", &["read:wearables"]).await?;
    set_grant(&a, "sam", "lucia", "caregiver", &["read:wearables"]).await?;

    let (s, body) = post_as(&a, "sam", &format!("/review/{review_item_id}/accept"), json!({})).await?;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "caller without cycle access must not move a cycle-supporting document via review accept: {body}"
    );
    assert_eq!(
        body["detail"]["code"], "insufficient_scope",
        "review accept move refusal must carry insufficient_scope code: {body}"
    );
    assert_eq!(
        body["detail"]["message"], "This document cannot be moved with your current access.",
        "review accept move refusal must name moving, not retracting: {body}"
    );
    assert!(
        !body.to_string().contains(&period.id.to_string()),
        "review accept move refusal must not leak the affected cycle period id: {body}"
    );
    let (doc_profile, period_status, item_status): (Option<Uuid>, String, String) = sqlx::query_as(
        "select (select profile_id from document where id = $1), \
         (select status from cycle_interval where id = $2), \
         (select status from review_item where id = $3)",
    )
    .bind(linked_doc.id)
    .bind(period.id)
    .bind(review_item_id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(doc_profile, Some(alex));
    assert_eq!(period_status, "current");
    assert_eq!(item_status, "open");
    Ok(())
}

#[tokio::test]
async fn cycle_374_superseded_day_hides_superseded_state_when_successor_is_hidden() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");

    // 1. Create an ordinary visible entry and period.
    let (s, e_row) = post(
        &a,
        "/profiles/alex/cycle",
        json!({"date": "2026-07-08", "flow": "light"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e_row}");
    let entry_id: Uuid = e_row["id"].as_str().context("entry id")?.parse()?;

    let (s, i_row) = post(
        &a,
        "/profiles/alex/cycle/intervals",
        json!({"start_on": "2026-07-08", "end_on": "2026-07-11"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{i_row}");
    let interval_id: Uuid = i_row["id"].as_str().context("interval id")?.parse()?;

    // 2. Supersede both with CGM-backed replacements (hidden from callers without read:wearables).
    let cgm_bytes = b"cgm-hidden-successor-state-374";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), cgm_bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-succ-374.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &sha,
                "text/csv",
                cgm_bytes.len() as i64,
            )
        },
    )
    .await?;
    sqlx::query(
        "update document set flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut tx,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc.id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")))
        }),
        Some(alex),
    )
    .await?;
    tx.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let alex_perm = effective_permission(
        &mut tx,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;
    ownhealth_core::private_records::correct_cycle_entry(
        &mut tx,
        &alex_perm,
        entry_id,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 7, 8).context("date")?,
            flow: Some("heavy".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        None,
        &ownhealth_core::provenance::SrcRef::Id(cgm_src.clone()),
        "person",
        "CGM hidden correction",
    )
    .await?;
    ownhealth_core::cycle_history::correct_interval(
        &mut tx,
        &alex_perm,
        interval_id,
        &ownhealth_core::cycle_history::CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 7, 8).context("date")?,
            end_on: Some(chrono::NaiveDate::from_ymd_opt(2026, 7, 12).context("date")?),
            start_precision: None,
            end_precision: None,
            classification: None,
            sensitivity: vec![],
        },
        None,
        &ownhealth_core::provenance::SrcRef::Id(cgm_src),
        "person",
        "CGM hidden period correction",
    )
    .await?;
    tx.commit().await?;

    // 3. Sam has Cycle read access (`read:records` + `read:sensitive`), WITHOUT `read:wearables`.
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;
    let mut c = a.rt.pool.acquire().await?;
    let sam_cookie = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    let alex_cookie = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    drop(c);

    // REST: versions, interval detail, interval list, and history must show the visible
    // predecessor as `current` with no `superseded_at` or `status_reason`.
    let (s, sam_versions) =
        get_review_json(&a, &sam_cookie, &format!("/profiles/alex/cycle/{entry_id}/versions")).await?;
    assert_eq!(s, StatusCode::OK, "{sam_versions}");
    let versions = sam_versions["versions"].as_array().context("versions array")?;
    assert_eq!(versions.len(), 1, "{sam_versions}");
    assert_eq!(
        versions[0]["lifecycle"], "current",
        "REST versions leaked superseded: {sam_versions}"
    );
    assert_eq!(versions[0]["status_reason"], Value::Null, "{sam_versions}");

    let (s, sam_interval) = get_review_json(
        &a,
        &sam_cookie,
        &format!("/profiles/alex/cycle/intervals/{interval_id}"),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{sam_interval}");
    assert_eq!(
        sam_interval["lifecycle"], "current",
        "REST interval detail leaked superseded: {sam_interval}"
    );
    assert_eq!(sam_interval["status_reason"], Value::Null, "{sam_interval}");

    let (s, sam_all_intervals) =
        get_review_json(&a, &sam_cookie, "/profiles/alex/cycle/intervals?lifecycle=all").await?;
    assert_eq!(s, StatusCode::OK, "{sam_all_intervals}");
    let items = sam_all_intervals["items"].as_array().context("items")?;
    assert_eq!(items.len(), 1, "{sam_all_intervals}");
    assert_eq!(items[0]["lifecycle"], "current", "{sam_all_intervals}");

    let (s, sam_hist_intervals) =
        get_review_json(&a, &sam_cookie, "/profiles/alex/cycle/intervals?lifecycle=history").await?;
    assert_eq!(s, StatusCode::OK, "{sam_hist_intervals}");
    assert_eq!(
        sam_hist_intervals["items"].as_array().map(Vec::len),
        Some(0),
        "REST history intervals must not show predecessor whose successor is hidden: {sam_hist_intervals}"
    );

    let (s, sam_rest_history) = get_review_json(
        &a,
        &sam_cookie,
        "/profiles/alex/cycle/history?from=2026-07-08&to=2026-07-12&as_of=2026-07-12",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{sam_rest_history}");
    let rest_entries = sam_rest_history["entries"].as_array().context("entries")?;
    assert_eq!(
        rest_entries.len(),
        1,
        "REST history must still show visible predecessor entry: {sam_rest_history}"
    );
    assert_eq!(rest_entries[0]["lifecycle"], "current", "{sam_rest_history}");
    let rest_intervals = sam_rest_history["intervals"].as_array().context("intervals")?;
    assert_eq!(
        rest_intervals.len(),
        1,
        "REST history must still show visible predecessor interval: {sam_rest_history}"
    );
    assert_eq!(rest_intervals[0]["lifecycle"], "current", "{sam_rest_history}");

    // MCP: list_cycle_entries (current/all/history) and get_cycle_history must also show the
    // visible predecessor as `current` and never `superseded`.
    let sam_tok = token(&a, "sam", &["alex"], &[], "full").await?;
    let sam_cur = tool(
        &a,
        &sam_tok,
        "list_cycle_entries",
        json!({"profile": "alex", "from": "2026-07-08", "to": "2026-07-08"}),
    )
    .await?;
    assert_eq!(tool_error(&sam_cur), None, "{sam_cur}");
    let cur_recs = sam_cur["structuredContent"]["data"]["records"]
        .as_array()
        .context("cur records")?;
    assert_eq!(
        cur_recs.len(),
        1,
        "MCP current entries must show visible predecessor: {sam_cur}"
    );
    assert_eq!(cur_recs[0]["lifecycle"], "current", "{sam_cur}");
    assert_eq!(cur_recs[0]["fields"]["flow"], "light", "{sam_cur}");

    let sam_all = tool(
        &a,
        &sam_tok,
        "list_cycle_entries",
        json!({"profile": "alex", "from": "2026-07-08", "to": "2026-07-08", "lifecycle": "all"}),
    )
    .await?;
    assert_eq!(tool_error(&sam_all), None, "{sam_all}");
    let all_recs = sam_all["structuredContent"]["data"]["records"]
        .as_array()
        .context("all records")?;
    assert_eq!(all_recs.len(), 1, "{sam_all}");
    assert_eq!(
        all_recs[0]["lifecycle"], "current",
        "MCP lifecycle=all leaked superseded: {sam_all}"
    );

    let sam_hist = tool(
        &a,
        &sam_tok,
        "list_cycle_entries",
        json!({"profile": "alex", "from": "2026-07-08", "to": "2026-07-08", "lifecycle": "history"}),
    )
    .await?;
    assert_eq!(tool_error(&sam_hist), None, "{sam_hist}");
    assert_eq!(
        sam_hist["structuredContent"]["data"]["records"]
            .as_array()
            .map(Vec::len),
        Some(0),
        "MCP lifecycle=history must not show predecessor whose successor is hidden: {sam_hist}"
    );

    let sam_mcp_hist = tool(
        &a,
        &sam_tok,
        "get_cycle_history",
        json!({"profile": "alex", "from": "2026-07-08", "to": "2026-07-12"}),
    )
    .await?;
    assert_eq!(tool_error(&sam_mcp_hist), None, "{sam_mcp_hist}");
    let periods = sam_mcp_hist["structuredContent"]["data"]["periods"]
        .as_array()
        .context("periods")?;
    assert_eq!(
        periods.len(),
        1,
        "MCP get_cycle_history must show visible predecessor period: {sam_mcp_hist}"
    );
    assert_eq!(periods[0]["lifecycle"], "current", "{sam_mcp_hist}");
    assert_eq!(
        sam_mcp_hist["structuredContent"]["data"]["coverage"]["logged"], 1,
        "{sam_mcp_hist}"
    );

    // Positive control: Alex (with read:wearables) still sees the real superseded state and successor.
    let (s, alex_versions) =
        get_review_json(&a, &alex_cookie, &format!("/profiles/alex/cycle/{entry_id}/versions")).await?;
    assert_eq!(s, StatusCode::OK, "{alex_versions}");
    let alex_v = alex_versions["versions"].as_array().context("alex versions")?;
    assert_eq!(alex_v.len(), 1, "{alex_versions}");
    assert_eq!(
        alex_v[0]["lifecycle"], "superseded",
        "owner must still see predecessor as superseded: {alex_versions}"
    );
    assert_eq!(
        alex_v[0]["status_reason"], "CGM hidden correction",
        "owner must still see predecessor correction reason: {alex_versions}"
    );

    let alex_tok = token(&a, "alex", &["alex"], &[], "full").await?;
    let alex_all = tool(
        &a,
        &alex_tok,
        "list_cycle_entries",
        json!({"profile": "alex", "from": "2026-07-08", "to": "2026-07-08", "lifecycle": "all"}),
    )
    .await?;
    assert_eq!(tool_error(&alex_all), None, "{alex_all}");
    let alex_recs = alex_all["structuredContent"]["data"]["records"]
        .as_array()
        .context("alex records")?;
    assert_eq!(alex_recs.len(), 2, "{alex_all}");
    assert!(alex_recs.iter().any(|r| r["lifecycle"] == "superseded"), "{alex_all}");
    assert!(alex_recs.iter().any(|r| r["lifecycle"] == "current"), "{alex_all}");
    Ok(())
}

#[tokio::test]
async fn cycle_374_daily_list_transitive_successor_and_moved_date_collision() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let alex_user = a.family.user("alex");
    let mut c = a.rt.pool.acquire().await?;
    let alex_cookie = create_session(&mut c, alex_user, None, None, "passkey").await?;
    drop(c);

    // Build a CGM-restricted source (requires read:wearables) and a manual source.
    let cgm_bytes = b"date,glucose\n2026-07-08,104\n";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), cgm_bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-374-edge.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &sha,
                "text/csv",
                cgm_bytes.len() as i64,
            )
        },
    )
    .await?;
    sqlx::query(
        "update document set flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    let cgm_src = ownhealth_core::provenance::ensure_src(
        &mut tx,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc.id),
            ..ownhealth_core::provenance::SrcIn::manual(Some(alex_user))
        }),
        Some(alex),
    )
    .await?;
    let make_src = |label: &str, kind: &str| {
        ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn {
            kind: kind.into(),
            profile_id: Some(alex),
            import_ref: (kind == "fhir_import").then(|| label.into()),
            label: Some(label.into()),
            ..ownhealth_core::provenance::SrcIn::manual(Some(alex_user))
        })
    };
    let alex_perm = effective_permission(&mut tx, &Principal::session(alex_user, a.family.household_id), alex).await?;

    // Case 1 (list_cycle): 2026-07-08 visible predecessor -> hidden CGM successor.
    let d1 = chrono::NaiveDate::from_ymd_opt(2026, 7, 8).context("d1")?;
    let e1 = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &alex_perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: d1,
            flow: Some("medium".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &make_src("e1", "manual"),
        "person",
    )
    .await?;
    ownhealth_core::private_records::correct_cycle_entry(
        &mut tx,
        &alex_perm,
        e1.id,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: d1,
            flow: Some("heavy".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        None,
        &ownhealth_core::provenance::SrcRef::Id(cgm_src.clone()),
        "person",
        "hidden cgm",
    )
    .await?;

    // Case 2 (transitive successor): 2026-07-15 visible t1 -> hidden CGM t2 -> visible import t3.
    let d2 = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).context("d2")?;
    let t1 = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &alex_perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: d2,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &make_src("t1", "manual"),
        "person",
    )
    .await?;
    let t2 = ownhealth_core::private_records::correct_cycle_entry(
        &mut tx,
        &alex_perm,
        t1.id,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: d2,
            flow: Some("medium".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        None,
        &ownhealth_core::provenance::SrcRef::Id(cgm_src.clone()),
        "person",
        "hidden mid",
    )
    .await?;
    let t3 = ownhealth_core::private_records::correct_cycle_entry(
        &mut tx,
        &alex_perm,
        t2.id,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: d2,
            flow: Some("heavy".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        None,
        &make_src("t3-import", "fhir_import"),
        "person",
        "visible final",
    )
    .await?;

    // Case 3 (moved correction + new visible current on old day):
    // 2026-07-20 visible m1 -> moved to hidden CGM m2 on 2026-07-21, plus new visible manual m3 on 2026-07-20.
    let d3 = chrono::NaiveDate::from_ymd_opt(2026, 7, 20).context("d3")?;
    let d3_moved = chrono::NaiveDate::from_ymd_opt(2026, 7, 21).context("d3_moved")?;
    let m1 = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &alex_perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: d3,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &make_src("m1", "manual"),
        "person",
    )
    .await?;
    ownhealth_core::private_records::correct_cycle_entry(
        &mut tx,
        &alex_perm,
        m1.id,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: d3_moved,
            flow: Some("heavy".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        None,
        &ownhealth_core::provenance::SrcRef::Id(cgm_src),
        "person",
        "moved hidden",
    )
    .await?;
    let m3 = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &alex_perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: alex,
            date: d3,
            flow: Some("medium".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &make_src("m3", "manual"),
        "person",
    )
    .await?;
    tx.commit().await?;

    // Sam has Cycle read access without read:wearables.
    set_grant(&a, "sam", "alex", "caregiver", &["read:records", "read:sensitive"]).await?;
    let mut c = a.rt.pool.acquire().await?;
    let sam_cookie = create_session(&mut c, a.family.user("sam"), None, None, "passkey").await?;
    drop(c);
    let sam_tok = token(&a, "sam", &["alex"], &[], "full").await?;

    // Verify Case 1: REST daily list (default current + history + derived cycles).
    let (s, daily_cur) = get_review_json(&a, &sam_cookie, "/profiles/alex/cycle?from=2026-07-08&to=2026-07-08").await?;
    assert_eq!(s, StatusCode::OK, "{daily_cur}");
    let cur_items = daily_cur["items"].as_array().context("daily cur items")?;
    assert_eq!(
        cur_items.len(),
        1,
        "daily list must include masked current: {daily_cur}"
    );
    assert_eq!(cur_items[0]["id"], e1.id.to_string(), "{daily_cur}");
    assert_eq!(cur_items[0]["lifecycle"], "current", "{daily_cur}");
    let derived = daily_cur["cycles"].as_array().context("derived cycles")?;
    assert!(
        derived.iter().any(|c| c["start_date"] == "2026-07-08"),
        "derived cycles must include masked current day: {daily_cur}"
    );
    let (s, daily_hist) = get_review_json(
        &a,
        &sam_cookie,
        "/profiles/alex/cycle?from=2026-07-08&to=2026-07-08&lifecycle=history",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{daily_hist}");
    assert_eq!(
        daily_hist["items"].as_array().map(Vec::len),
        Some(0),
        "daily history must not return masked-current entry: {daily_hist}"
    );

    // Verify Case 2: transitive visible successor keeps t1 superseded in REST and MCP.
    let (s, trans_rest) = get_review_json(
        &a,
        &sam_cookie,
        "/profiles/alex/cycle?from=2026-07-15&to=2026-07-15&lifecycle=all",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{trans_rest}");
    let trans_items = trans_rest["items"].as_array().context("trans rest items")?;
    assert_eq!(trans_items.len(), 2, "{trans_rest}");
    let t1_rest = trans_items
        .iter()
        .find(|v| v["id"] == t1.id.to_string())
        .context("t1 rest")?;
    let t3_rest = trans_items
        .iter()
        .find(|v| v["id"] == t3.id.to_string())
        .context("t3 rest")?;
    assert_eq!(
        t1_rest["lifecycle"], "superseded",
        "t1 must stay superseded when transitive successor t3 is visible: {trans_rest}"
    );
    assert_eq!(t3_rest["lifecycle"], "current", "{trans_rest}");

    let trans_mcp = tool(
        &a,
        &sam_tok,
        "list_cycle_entries",
        json!({"profile": "alex", "from": "2026-07-15", "to": "2026-07-15", "lifecycle": "all"}),
    )
    .await?;
    assert_eq!(tool_error(&trans_mcp), None, "{trans_mcp}");
    let trans_recs = trans_mcp["structuredContent"]["data"]["records"]
        .as_array()
        .context("trans mcp records")?;
    assert_eq!(trans_recs.len(), 2, "{trans_mcp}");
    assert_eq!(
        trans_recs.iter().filter(|r| r["lifecycle"] == "current").count(),
        1,
        "MCP must have exactly one current entry when transitive successor is visible: {trans_mcp}"
    );
    assert_eq!(
        trans_recs.iter().filter(|r| r["lifecycle"] == "superseded").count(),
        1,
        "MCP must keep t1 superseded when transitive successor is visible: {trans_mcp}"
    );

    // Verify Case 3: moved correction + new visible current on old day yields only m3 as current (no duplicate day).
    let (s, moved_rest) =
        get_review_json(&a, &sam_cookie, "/profiles/alex/cycle?from=2026-07-20&to=2026-07-20").await?;
    assert_eq!(s, StatusCode::OK, "{moved_rest}");
    let moved_items = moved_rest["items"].as_array().context("moved rest items")?;
    assert_eq!(
        moved_items.len(),
        1,
        "old day must have only one current entry when a new visible current exists: {moved_rest}"
    );
    assert_eq!(moved_items[0]["id"], m3.id.to_string(), "{moved_rest}");

    let moved_mcp = tool(
        &a,
        &sam_tok,
        "list_cycle_entries",
        json!({"profile": "alex", "from": "2026-07-20", "to": "2026-07-20"}),
    )
    .await?;
    assert_eq!(tool_error(&moved_mcp), None, "{moved_mcp}");
    let moved_recs = moved_mcp["structuredContent"]["data"]["records"]
        .as_array()
        .context("moved mcp records")?;
    assert_eq!(
        moved_recs.len(),
        1,
        "MCP old day must have only one current entry: {moved_mcp}"
    );
    assert_eq!(moved_recs[0]["fields"]["flow"], "medium", "{moved_mcp}");
    let _ = alex_cookie;
    Ok(())
}

/// The period came with a file that was retracted since, and a second file supports it through a link alone. Moving
/// that file would take the period along: Sam, who has no Cycle access, is told only that the file cannot move, and
/// Alex is told why.
#[tokio::test]
async fn a_period_that_names_a_file_only_through_a_link_holds_it() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};
    use ownhealth_core::provenance::{SrcIn, create_src};

    let a = app().await?;
    let (alex, user) = (a.family.profile("alex"), a.family.user("alex"));
    let (first, period) = period_saved_from_a_file(&a, false).await?;
    let bytes = b"date,glucose\n2026-08-20,108\n";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let linked = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("linked-period.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, "text/csv", bytes.len() as i64)
        },
    )
    .await?
    .id;
    let source = SrcIn {
        document_id: Some(linked),
        profile_id: Some(alex),
        ..SrcIn::manual(Some(user))
    };
    let source = create_src(&mut tx, &source).await?;
    sqlx::query("insert into cycle_source_link (profile_id, interval_id, src_id) values ($1, $2, $3)")
        .bind(alex)
        .bind(period)
        .bind(&source)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let uri = format!("/documents/{first}/retract");
    let (s, body) = post_as(&a, "alex", &uri, json!({"reason": "wrong file"})).await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let kept = (Some(alex), "current".to_string());
    assert_eq!(file_and_period(&a, linked, period).await?, kept, "the link keeps it");

    for profile in ["alex", "lucia"] {
        set_grant(&a, "sam", profile, "caregiver", &["read:wearables"]).await?;
    }
    let uri = format!("/documents/{linked}/assign");
    let (s, body) = post_as(&a, "sam", &uri, json!({"profile": "lucia"})).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["detail"]["code"], "insufficient_scope", "{body}");
    assert_eq!(
        body["detail"]["message"], "This document cannot be moved with your current access.",
        "{body}"
    );
    let (s, body) = post_as(&a, "alex", &uri, json!({"profile": "lucia"})).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("saved from this file"), "{body}");
    assert_eq!(file_and_period(&a, linked, period).await?, kept);
    Ok(())
}
