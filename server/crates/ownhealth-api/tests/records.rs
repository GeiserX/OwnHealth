//! Lane C routes (`tests/imports/test_records_api.py`): records (list, add, correct, retract) and
//! manual observations, each test on its own throwaway database as a browser session.

use axum::body::Body;
use http::{Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::observations::get_observation;
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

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

async fn cookie(a: &App, who: &str) -> anyhow::Result<String> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user(who), None, None, "passkey").await?;
    Ok(format!("{COOKIE}={secret}"))
}

async fn send(a: &App, req: Request<Body>) -> anyhow::Result<(StatusCode, Value)> {
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

async fn get(a: &App, who: &str, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::get(uri)
        .header(header::COOKIE, cookie(a, who).await?)
        .body(Body::empty())?;
    send(a, req).await
}

async fn post(a: &App, who: &str, uri: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::post(uri)
        .header(header::COOKIE, cookie(a, who).await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))?;
    send(a, req).await
}

fn merge(base: &Value, extra: Value) -> Value {
    let mut out = base.clone();
    if let (Some(o), Value::Object(e)) = (out.as_object_mut(), extra) {
        o.extend(e);
    }
    out
}

#[tokio::test]
async fn records_add_correct_retract_with_history() -> R {
    let a = app().await?;
    let (s, first) = post(
        &a,
        "alex",
        "/profiles/lucia/records/allergy",
        json!({"substance": "Peanut", "criticality": "high", "reaction_text": "Hives"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    assert_eq!(
        (&first["title"], &first["status"]),
        (&json!("Peanut"), &json!("current"))
    );
    assert!(first["src"].as_str().unwrap_or_default().starts_with("src_"));
    let fid = first["id"].as_str().unwrap_or_default().to_string();
    let (s, second) = post(
        &a,
        "alex",
        &format!("/profiles/lucia/records/allergy/{fid}/correct"),
        json!({"substance": "Peanut", "criticality": "low", "reason": "allergist re-test"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    assert_eq!(second["supersedes"], json!(fid));
    assert_eq!(second["detail"]["criticality"], "low");
    let sid = second["id"].as_str().unwrap_or_default().to_string();
    let (_, items) = get(&a, "alex", "/profiles/lucia/records/allergy").await?;
    let ids: Vec<&Value> = items["items"]
        .as_array()
        .map(|v| v.iter().map(|i| &i["id"]).collect())
        .unwrap_or_default();
    assert_eq!(ids, vec![&json!(sid)]);
    let (_, hist) = get(&a, "alex", "/profiles/lucia/records/allergy?history=true").await?;
    let hist = hist["items"].as_array().cloned().unwrap_or_default();
    let pairs: Vec<(Value, Value)> = hist.iter().map(|i| (i["id"].clone(), i["status"].clone())).collect();
    assert_eq!(
        pairs,
        vec![(json!(sid), json!("current")), (json!(fid), json!("superseded"))]
    );
    assert_eq!(hist[1]["status_reason"], "allergist re-test");
    // retract the current version with a reason; nothing is deleted
    let (s, out) = post(
        &a,
        "alex",
        &format!("/profiles/lucia/records/allergy/{sid}/retract"),
        json!({"reason": "entered in error"}),
    )
    .await?;
    assert_eq!((s, &out["status"]), (StatusCode::OK, &json!("retracted")));
    let (_, now) = get(&a, "alex", "/profiles/lucia/records/allergy").await?;
    assert_eq!(now["items"], json!([]));
    let (_, history) = get(&a, "alex", "/profiles/lucia/records/allergy?history=true").await?;
    let history = history["items"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing history"))?;
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["id"], sid);
    assert_eq!(history[0]["status"], "retracted");
    assert_eq!(history[1]["status"], "superseded");
    let (s, version) = get(&a, "alex", &format!("/profiles/lucia/records/allergy/{fid}")).await?;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(version["status"], "superseded");
    assert_eq!(version["src"], first["src"]);
    let (s, foreign) = get(&a, "alex", &format!("/profiles/alex/records/allergy/{fid}")).await?;
    assert_eq!(
        (s, &foreign["detail"]["code"]),
        (StatusCode::NOT_FOUND, &json!("unknown"))
    );
    // correcting a retracted version is a lifecycle conflict
    let (s, _) = post(
        &a,
        "alex",
        &format!("/profiles/lucia/records/allergy/{sid}/correct"),
        json!({"substance": "Peanut"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CONFLICT);
    let lucia = a.family.profile("lucia");
    let n: i64 = sqlx::query_scalar("select count(*) from allergy where profile_id = $1")
        .bind(lucia)
        .fetch_one(&a.rt.pool)
        .await?;
    let actions: Vec<String> =
        sqlx::query_scalar("select action from audit_event where profile_id = $1 and tool = 'records' order by id")
            .bind(lucia)
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(n, 2);
    assert_eq!(
        actions,
        vec!["write", "correct", "read", "read", "retract", "read", "read", "read"]
    );
    Ok(())
}

/// The Python case also sends a personal access token, which may not write over REST whatever its
/// scopes. Here `Caller` refuses every token before the route runs (lane I), so that part lives in
/// the auth tests.
#[tokio::test]
async fn record_validation_and_permissions() -> R {
    let a = app().await?;
    let (s, _) = post(
        &a,
        "alex",
        "/profiles/lucia/records/medication",
        json!({"strength": "5 mg"}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = get(&a, "alex", "/profiles/lucia/records/vaccine").await?; // unknown kind
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    // Alex is a viewer on Sam: reads the summary only, writes nothing
    let (s, _) = post(
        &a,
        "alex",
        "/profiles/sam/records/condition",
        json!({"text": "Migraine"}),
    )
    .await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = get(&a, "alex", "/profiles/sam/records/condition").await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Sam has no grant on Carmen
    let (s, body) = get(&a, "sam", "/profiles/carmen/records/condition").await?;
    assert_eq!(
        (s, &body["detail"]["code"]),
        (StatusCode::NOT_FOUND, &json!("profile_not_granted"))
    );
    Ok(())
}

/// A diagnosis that ends before it began, a medicine stopped before it started, or a correction that
/// moves either date past the other is refused with `date_range`, naming the end field and the start.
/// The same day is a range, and an unknown end is fine.
#[tokio::test]
async fn an_end_before_the_start_is_refused_for_every_record_kind() -> R {
    let a = app().await?;
    for (kind, body, end, start) in [
        (
            "condition",
            json!({"text": "Synthetic asthma", "clinical_status": "resolved", "onset": "2020-02-01", "abatement": "2019-01-01"}),
            "abatement",
            "onset",
        ),
        (
            "medication",
            json!({"name": "Synthetic levothyroxine", "med_status": "stopped", "started": "2020-03-01", "stopped": "2020-02-28"}),
            "stopped",
            "started",
        ),
        (
            "visit",
            json!({"period_start": "2026-05-12T10:00:00+00:00", "period_end": "2026-05-11T10:00:00+00:00"}),
            "period_end",
            "period_start",
        ),
    ] {
        let uri = format!("/profiles/alex/records/{kind}");
        let (s, refused) = post(&a, "alex", &uri, body.clone()).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{kind}: {refused}");
        assert_eq!(refused["detail"]["code"], "date_range", "{kind}: {refused}");
        assert_eq!(refused["detail"]["field"], end, "{kind}");
        assert_eq!(refused["detail"]["start_field"], start, "{kind}");
    }
    // the same day saves; a correction that moves the end before the start is refused the same way
    let (s, saved) = post(
        &a,
        "alex",
        "/profiles/alex/records/condition",
        json!({"text": "Synthetic asthma", "clinical_status": "resolved", "onset": "2020-02-01", "abatement": "2020-02-01"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{saved}");
    let id = saved["id"].as_str().unwrap_or_default();
    let (s, refused) = post(
        &a,
        "alex",
        &format!("/profiles/alex/records/condition/{id}/correct"),
        json!({"text": "Synthetic asthma", "clinical_status": "resolved", "onset": "2020-02-01", "abatement": "2019-01-01", "reason": "typo"}),
    )
    .await?;
    assert_eq!(
        (s, &refused["detail"]["code"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &json!("date_range")),
        "{refused}"
    );
    let (s, saved) = post(
        &a,
        "alex",
        "/profiles/alex/records/medication",
        json!({"name": "Synthetic levothyroxine", "started": "2020-03-01", "stopped": null}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{saved}");
    Ok(())
}

/// A value typed in error is withdrawn from the biomarker screen: the row turns retracted with its
/// reason and leaves the trend; nothing is deleted. A reason is required, another profile's value or
/// one the writer may not read is unknown, and a viewer cannot withdraw.
#[tokio::test]
async fn a_lab_value_can_be_withdrawn_with_a_reason() -> R {
    let a = app().await?;
    let body = json!({"name": "Glucosa", "value": "105", "unit": "mg/dL", "effective_at": "2026-11-06T08:00:00+01:00"});
    let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let id = first["id"].as_str().unwrap_or_default().to_string();
    let group = first["alias_group"].as_str().unwrap_or_default().to_string();
    let (s, trend) = get(&a, "alex", &format!("/profiles/alex/trend?code={group}")).await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    // each point names its observation, so the screen can correct or withdraw that row
    assert_eq!(trend["points"][0]["id"], json!(id), "{trend}");
    let uri = format!("/profiles/alex/observations/{id}/retract");
    let (s, refused) = post(&a, "alex", &uri, json!({})).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    // a reason of spaces says nothing: refused as too short, before any change
    let (s, refused) = post(&a, "alex", &uri, json!({"reason": "   "})).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["detail"][0]["loc"], json!(["body", "reason"]), "{refused}");
    let (s, refused) = post(
        &a,
        "alex",
        &format!("/profiles/lucia/observations/{id}/retract"),
        json!({"reason": "x"}),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{refused}");
    let (s, refused) = post(&a, "sam", &uri, json!({"reason": "x"})).await?;
    assert!(
        s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND,
        "{s} {refused}"
    );
    let (s, out) = post(&a, "alex", &uri, json!({"reason": "typed 105 instead of 95"})).await?;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(
        (out["status"].as_str(), out["status_reason"].as_str()),
        (Some("retracted"), Some("typed 105 instead of 95"))
    );
    let row = get_observation(&mut *a.rt.pool.acquire().await?, Uuid::parse_str(&id)?)
        .await?
        .expect("kept");
    assert_eq!(row.status, "retracted");
    let (_, trend) = get(&a, "alex", &format!("/profiles/alex/trend?code={group}")).await?;
    assert!(trend["points"].as_array().is_none_or(Vec::is_empty), "{trend}");
    // a second withdrawal of the same row is a conflict, not a second change
    let (s, _) = post(&a, "alex", &uri, json!({"reason": "again"})).await?;
    assert_eq!(s, StatusCode::CONFLICT);
    // one audit row says who withdrew which value
    let audited: Vec<(String, Option<String>, Option<Vec<String>>)> = sqlx::query_as(
        "select action, resource_type, resource_ids from audit_event where profile_id = $1 and tool = 'records' \
         and action = 'retract'",
    )
    .bind(a.family.profile("alex"))
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(
        audited,
        vec![(
            "retract".to_string(),
            Some("observation".to_string()),
            Some(vec![id.clone()])
        )]
    );

    // a sensitive value is unknown to a writer without read:sensitive (Alex on Carmen), and stays
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let hidden = commit_observation(
        &mut *a.rt.pool.acquire().await?,
        &ObservationIn::from_json(json!({
            "profile_id": a.family.profile("carmen"), "category": "vital-signs", "printed_name": "Synthetic weight",
            "printed_value": "65", "alias_group": "synthetic_weight", "derivation_version": "test",
            "effective_at": "2024-01-01T14:00:00Z", "sensitivity": ["reproductive"]
        }))?,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("import"),
    )
    .await?;
    let (s, refused) = post(
        &a,
        "alex",
        &format!("/profiles/carmen/observations/{}/retract", hidden.id),
        json!({"reason": "Synthetic reason"}),
    )
    .await?;
    assert_eq!(
        (s, &refused["detail"]["code"]),
        (StatusCode::NOT_FOUND, &json!("unknown")),
        "{refused}"
    );
    let row = get_observation(&mut *a.rt.pool.acquire().await?, hidden.id)
        .await?
        .expect("kept");
    assert_eq!(row.status, "current");
    Ok(())
}

/// One category-to-scope table for reading and withdrawing an observation: a survey answer reads
/// with `read:vitals`, as over MCP and in the export. A caregiver granted only `read:records` can
/// neither read it nor withdraw it; one granted `read:vitals` can do both.
#[tokio::test]
async fn a_survey_answer_reads_and_withdraws_with_the_same_scope() -> R {
    let a = app().await?;
    let body = json!({"name": "Tabaquismo", "value": "Nunca ha fumado", "loinc": "72166-2",
                      "value_code": "266919005", "category": "survey", "effective_at": "2026-11-06T12:00:00Z"});
    let (s, made) = post(&a, "alex", "/profiles/alex/manual-observations", body).await?;
    assert_eq!(s, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap_or_default().to_string();
    let grant = async |a: &App, scope: &str| -> anyhow::Result<()> {
        sqlx::query(
            "insert into profile_grant (user_id, profile_id, role, categories, granted_by) \
             values ($1, $2, 'caregiver', array[$4], $3) \
             on conflict (user_id, profile_id) do update set role = 'caregiver', categories = array[$4]",
        )
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(a.family.user("alex"))
        .bind(scope)
        .execute(&a.rt.pool)
        .await?;
        Ok(())
    };
    let listed = |v: &Value| {
        v["items"]
            .as_array()
            .is_some_and(|i| i.iter().any(|o| o["id"] == json!(id)))
    };
    let read = "/profiles/alex/observations?category=survey";
    let uri = format!("/profiles/alex/observations/{id}/retract");

    grant(&a, "read:records").await?;
    let (s, v) = get(&a, "sam", read).await?;
    assert_eq!(
        (s, &v["detail"]["code"]),
        (StatusCode::FORBIDDEN, &json!("insufficient_scope")),
        "{v}"
    );
    let (s, v) = get(&a, "sam", "/profiles/alex/observations").await?;
    assert!(s != StatusCode::OK || !listed(&v), "{s} {v}");
    let (s, v) = post(&a, "sam", &uri, json!({"reason": "Synthetic reason"})).await?;
    assert_eq!(
        (s, &v["detail"]["code"]),
        (StatusCode::NOT_FOUND, &json!("unknown")),
        "{v}"
    );

    grant(&a, "read:vitals").await?;
    let (s, v) = get(&a, "sam", read).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(listed(&v), "{v}");
    let (s, v) = post(&a, "sam", &uri, json!({"reason": "Synthetic reason"})).await?;
    assert_eq!((s, &v["status"]), (StatusCode::OK, &json!("retracted")), "{v}");
    Ok(())
}

/// A withdrawn value leaves every reader, not only the trend: the rules no longer weigh it, the
/// International Patient Summary leaves it out, and an agent's trend over MCP no longer lists it.
#[tokio::test]
async fn a_withdrawn_lab_value_leaves_the_rules_the_export_and_mcp() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let today = chrono::Utc::now().date_naive();
    let body = json!({"name": "Glucose", "loinc": "2345-7", "value": "141.7", "unit": "mg/dL",
                      "effective_at": "2026-11-06T08:00:00+01:00"});
    let (s, made) = post(&a, "alex", "/profiles/alex/manual-observations", body).await?;
    assert_eq!(s, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap_or_default().to_string();
    let group = made["alias_group"].as_str().unwrap_or_default().to_string();

    ownhealth_mcp::register();
    let token = ownhealth_auth::tokens::create_token(
        &mut *a.rt.pool.acquire().await?,
        &ownhealth_auth::tokens::TokenIn {
            user_id: a.family.user("alex"),
            label: "synthetic labs reader",
            profile_ids: vec![alex],
            scopes: vec!["read:summary".into(), "read:labs".into()],
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?
    .plaintext;
    let mcp_points = async |a: &App| -> anyhow::Result<Value> {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "get_trend", "arguments": {"profile": "alex", "code": group, "window": "all"},
                       "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                                 "io.modelcontextprotocol/clientCapabilities": {}}}});
        let req = Request::post("/mcp")
            .header("host", "127.0.0.1:8080")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", "get_trend")
            .body(Body::from(call.to_string()))?;
        let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 22).await?;
        let answer: Value = serde_json::from_slice(&bytes)?;
        Ok(answer["result"]["structuredContent"]["data"]["points"].clone())
    };
    let ips = async |a: &App| -> anyhow::Result<String> {
        let mut tx = a.rt.pool.begin().await?;
        let out = ownhealth_ops::ips::build(&mut tx, alex, &ownhealth_core::access::all_scopes(), "en", today).await?;
        tx.rollback().await?;
        Ok(out.bundle.to_string())
    };
    let rules = async |a: &App| -> anyhow::Result<&'static str> {
        Ok(ownhealth_rules::status_word(&mut *a.rt.pool.acquire().await?, alex, &group, today).await?)
    };

    // each reader sees the value before it is withdrawn
    let points = mcp_points(&a).await?;
    assert_eq!(points.as_array().map(Vec::len), Some(1), "{points}");
    assert!(ips(&a).await?.contains("141.7"));
    assert_ne!(rules(&a).await?, "nodata");

    let (s, out) = post(
        &a,
        "alex",
        &format!("/profiles/alex/observations/{id}/retract"),
        json!({"reason": "Synthetic wrong sample"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{out}");
    let points = mcp_points(&a).await?;
    assert!(points.as_array().is_none_or(Vec::is_empty), "{points}");
    assert!(!ips(&a).await?.contains("141.7"));
    assert_eq!(rules(&a).await?, "nodata");
    Ok(())
}

/// A correction from the biomarker screen names only the day it shows: the corrected value keeps the
/// time it was drawn, so two draws on one day keep their order. A correction to another day is dated
/// that day.
#[tokio::test]
async fn a_same_day_correction_keeps_the_time_it_was_drawn() -> R {
    let a = app().await?;
    let body = json!({"name": "Glucosa", "value": "105", "unit": "mg/dL", "effective_at": "2026-11-06T08:00:00+01:00"});
    let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let (s, fixed) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Glucosa", "value": "95", "unit": "mg/dL", "effective_at": "2026-11-06",
               "corrects": first["id"], "reason": "typo"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{fixed}");
    let row = get_observation(
        &mut *a.rt.pool.acquire().await?,
        Uuid::parse_str(fixed["id"].as_str().unwrap_or_default())?,
    )
    .await?
    .expect("the correction");
    assert_eq!(
        (row.effective_precision.as_str(), row.effective_at.to_rfc3339()),
        ("exact", "2026-11-06T07:00:00+00:00".to_string())
    );
    assert_eq!(row.effective_offset_minutes, Some(60));

    let (s, moved) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Glucosa", "value": "95", "unit": "mg/dL", "effective_at": "2026-11-07",
               "corrects": fixed["id"], "reason": "wrong day"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{moved}");
    let row = get_observation(
        &mut *a.rt.pool.acquire().await?,
        Uuid::parse_str(moved["id"].as_str().unwrap_or_default())?,
    )
    .await?
    .expect("the correction");
    assert_eq!(
        (row.effective_precision.as_str(), row.effective_at.date_naive()),
        ("date", chrono::NaiveDate::from_ymd_opt(2026, 11, 7).expect("a day"))
    );
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Row {
    status: String,
    status_reason: Option<String>,
    accepted_by: String,
    source_kind: String,
    category: String,
    /// `str(Decimal)` of the numeric column, read as text.
    value_num: Option<String>,
    reviewed_by: Option<Uuid>,
    kind: String,
    actor_id: Option<Uuid>,
}

#[tokio::test]
async fn manual_observation_and_its_correction() -> R {
    let a = app().await?;
    let body = json!({
        "name": "Peso",
        "value": "81,4",
        "unit": "kg",
        "effective_at": "2026-11-06T08:00:00+01:00",
        "category": "vital-signs",
        "note": "after breakfast",
    });
    let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let (s, second) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        merge(
            &body,
            json!({"value": "80,4", "corrects": first["id"], "reason": "typo"}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    assert_eq!(second["supersedes"], first["id"]);
    let rows: Vec<Row> = sqlx::query_as(
        "select o.status, o.status_reason, o.accepted_by, o.source_kind, o.category, o.value_num::text as value_num, \
         o.reviewed_by, s.kind, s.actor_id from observation o join src s on s.id = o.src_id \
         where o.profile_id = $1 order by o.recorded_at, o.supersedes nulls first",
    )
    .bind(a.family.profile("alex"))
    .fetch_all(&a.rt.pool)
    .await?;
    let got: Vec<(&str, Option<&str>)> = rows
        .iter()
        .map(|x| (x.status.as_str(), x.value_num.as_deref()))
        .collect();
    assert_eq!(got, vec![("superseded", Some("81.4")), ("current", Some("80.4"))]);
    assert_eq!(rows[0].status_reason.as_deref(), Some("typo"));
    let kinds: BTreeSet<(&str, &str, &str, &str)> = rows
        .iter()
        .map(|x| {
            (
                x.accepted_by.as_str(),
                x.source_kind.as_str(),
                x.category.as_str(),
                x.kind.as_str(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        BTreeSet::from([("person", "self_reported", "vital-signs", "manual")])
    );
    let alex = a.family.user("alex");
    assert!(
        rows.iter()
            .all(|x| x.actor_id == Some(alex) && x.reviewed_by == Some(alex))
    );
    let (note, _): (String, String) = sqlx::query_as("select body, attach_to from note where attach_to = $1")
        .bind(first["src"].as_str().unwrap_or_default())
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(note, "after breakfast");
    // no offset, or someone else's observation, is refused
    let (s, _) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        merge(&body, json!({"effective_at": "2026-11-06T08:00:00"})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = post(
        &a,
        "alex",
        "/profiles/lucia/manual-observations",
        merge(&body, json!({"corrects": first["id"], "reason": "x"})),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn manual_observation_refuses_words_and_future_dates() -> R {
    let a = app().await?;
    let body = json!({"name": "Glucosa", "value": "92", "unit": "mg/dL", "effective_at": "2026-11-06T08:00:00+01:00"});
    for bad in [json!({"value": "abc"}), json!({"effective_at": "2031-01-01T08:00:00Z"})] {
        let (s, out) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            merge(&body, bad.clone()),
        )
        .await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad} {out}");
        assert_eq!(out["detail"]["code"], "bad_input", "{bad} {out}");
    }
    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        merge(&body, json!({"value": "5,4"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{out}");
    // the first value of a marker, with no printed range, has nothing to be compared with
    let (s, t) = get(&a, "alex", "/profiles/alex/trend?code=Glucosa&window=P5Y").await?;
    assert_eq!(s, StatusCode::OK, "{t}");
    assert_eq!(t["points"].as_array().map(Vec::len), Some(1), "{t}");
    assert_eq!(t["points"][0]["status"], Value::Null, "{t}");
    // a value dated after today (stored before this check existed) is not drawn
    let mut tx = a.rt.pool.begin().await?;
    // rows are immutable; the test bypasses the trigger to plant an old bad row
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update observation set effective_at = now() + interval '400 days' where id = $1")
        .bind(Uuid::parse_str(out["id"].as_str().unwrap_or_default())?)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let (_, t) = get(&a, "alex", "/profiles/alex/trend?code=Glucosa&window=P5Y").await?;
    assert_eq!(t["points"], json!([]), "{t}");
    Ok(())
}

#[tokio::test]
async fn manual_observation_refuses_a_blank_name_or_value() -> R {
    let a = app().await?;
    let body = json!({"name": "Peso", "value": "81,4", "unit": "kg", "effective_at": "2026-11-06T08:00:00+01:00"});
    for blank in [json!({"name": "   "}), json!({"value": "  "})] {
        let (s, out) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            merge(&body, blank.clone()),
        )
        .await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{blank} {out}");
    }
    Ok(())
}

#[tokio::test]
async fn manual_observation_validation_reports_plain_field_errors() -> R {
    let a = app().await?;
    let (status, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "value": "1".repeat(101),
            "value_cmp": "==",
            "unit": 10,
            "ref_high": "abc",
            "date": "2026-03-01",
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
    let errors = out["detail"].as_array().expect("field errors");
    let fields: Vec<_> = errors.iter().map(|e| (&e["loc"][1], &e["type"], &e["msg"])).collect();
    assert_eq!(
        fields,
        [
            (&json!("name"), &json!("missing"), &json!("This field is missing.")),
            (
                &json!("value"),
                &json!("string_too_long"),
                &json!("The text is longer than 100 characters.")
            ),
            (&json!("unit"), &json!("string_type"), &json!("The value is not text.")),
            (
                &json!("value_cmp"),
                &json!("literal_error"),
                &json!("The comparator is not recognized. Valid comparators are <, <=, >, and >=."),
            ),
            (
                &json!("ref_high"),
                &json!("decimal_parsing"),
                &json!("The value is not a number.")
            ),
        ]
    );
    Ok(())
}

/// The smoking status block: a coded answer (SNOMED CT) to LOINC 72166-2, stored as the code with the
/// words the person saw, and read by the risk calculators.
#[tokio::test]
async fn manual_smoking_status_is_stored_as_its_code() -> R {
    let a = app().await?;
    let body = json!({
        "name": "Tabaquismo",
        "value": "Nunca ha fumado",
        "loinc": "72166-2",
        "value_code": "266919005",
        "category": "survey",
        "effective_at": "2026-11-06T12:00:00Z",
    });
    let (s, out) = post(&a, "alex", "/profiles/alex/manual-observations", body.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{out}");
    assert_eq!(out["alias_group"], "smoking_status", "{out}");
    let (code, num, loinc): (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as("select value_code, value_num::text, loinc from observation where id = $1")
            .bind(Uuid::parse_str(out["id"].as_str().unwrap_or_default())?)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(
        (code.as_deref(), num, loinc.as_deref()),
        (Some("266919005"), None, Some("72166-2"))
    );
    let (s, calc) = get(&a, "alex", "/profiles/alex/calculators?lang=en").await?;
    assert_eq!(s, StatusCode::OK, "{calc}");
    let score2 = calc["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| i["id"] == "score2")
        .cloned()
        .unwrap_or_default();
    let smoking = score2["inputs"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| i["group"] == "smoking_status")
        .cloned();
    assert_eq!(
        smoking.map(|i| i["text"].clone()),
        Some(json!("never smoked")),
        "{score2}"
    );
    // a code needs its LOINC question, and only the smoking answers are taken
    for bad in [
        json!({"loinc": null}),
        json!({"value_code": "12345"}),
        json!({"loinc": "8480-6"}),
        json!({"category": "laboratory"}),
    ] {
        let (s, out) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            merge(&body, bad.clone()),
        )
        .await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad} {out}");
    }
    Ok(())
}

/// A coded answer sent with no category is stored as a survey answer, so it never lands in the lab
/// list; the same post with category laboratory is refused above.
#[tokio::test]
async fn a_coded_answer_without_category_is_a_survey_answer() -> R {
    let a = app().await?;
    let body = json!({
        "name": "Tabaquismo",
        "value": "fuma",
        "loinc": "72166-2",
        "value_code": "77176002",
        "effective_at": "2026-11-06T12:00:00Z",
    });
    let (s, out) = post(&a, "alex", "/profiles/alex/manual-observations", body).await?;
    assert_eq!(s, StatusCode::CREATED, "{out}");
    let category: String = sqlx::query_scalar("select category from observation where id = $1")
        .bind(Uuid::parse_str(out["id"].as_str().unwrap_or_default())?)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(category, "survey");
    let (s, labs) = get(
        &a,
        "alex",
        "/profiles/alex/observations?category=laboratory&q=Tabaquismo",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{labs}");
    assert!(
        !labs.to_string().contains("smoking_status") && !labs.to_string().contains("fuma"),
        "{labs}"
    );
    // the control: the same search without a category filter finds it
    let (_, all) = get(&a, "alex", "/profiles/alex/observations?q=Tabaquismo").await?;
    assert!(all.to_string().contains("smoking_status"), "{all}");
    Ok(())
}

/// What the record form sends for a diagnosis or an allergy typed by hand: a diagnosis resolved on a day
/// nobody knows, one only suspected, and an allergy nobody confirmed with its severity. Each is stored as
/// sent, a correction keeps what it does not change, and the timeline says the same words the form chose.
#[tokio::test]
async fn a_hand_typed_diagnosis_or_allergy_keeps_its_status_and_the_timeline_says_it() -> R {
    let app = app().await?;
    let a = &app;
    let add = |kind: &str, body: Value| {
        let uri = format!("/profiles/lucia/records/{kind}");
        async move { post(a, "alex", &uri, body).await }
    };
    let (s, over) = add(
        "condition",
        json!({"text": "Bronquitis sintética", "onset": "2019-02-01", "abatement": null,
               "clinical_status": "resolved", "verification_status": "confirmed"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{over}");
    assert_eq!(
        (
            &over["detail"]["clinical_status"],
            &over["detail"]["abatement"],
            &over["detail"]["verification_status"]
        ),
        (&json!("resolved"), &Value::Null, &json!("confirmed"))
    );
    let (s, undated) = add(
        "condition",
        json!({"text": "Sinusitis sintética", "clinical_status": "resolved"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{undated}");
    assert!(undated["detail"]["onset"].is_null());
    let (s, guess) = add(
        "condition",
        json!({"text": "Asma sintética", "onset": "2021-05-03", "clinical_status": "inactive",
               "verification_status": "provisional"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{guess}");
    // a relapse with no end date still says so on the timeline
    let (s, back) = add(
        "condition",
        json!({"text": "Migraña sintética", "onset": "2020-01-01", "clinical_status": "relapse"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{back}");
    let (s, recurring) = add(
        "condition",
        json!({"text": "Dermatitis sintética", "onset": "2020-02-01", "clinical_status": "recurrence"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{recurring}");
    let (s, allergy) = add(
        "allergy",
        json!({"substance": "Amoxicilina sintética", "reaction_text": null, "verification_status": "unconfirmed",
               "criticality": "unable-to-assess"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{allergy}");
    assert_eq!(
        (
            &allergy["detail"]["verification_status"],
            &allergy["detail"]["criticality"]
        ),
        (&json!("unconfirmed"), &json!("unable-to-assess"))
    );
    // a correction that only confirms the allergy keeps its severity
    let aid = allergy["id"].as_str().unwrap_or_default();
    let (s, fixed) = post(
        a,
        "alex",
        &format!("/profiles/lucia/records/allergy/{aid}/correct"),
        merge(
            &allergy["detail"],
            json!({"verification_status": "confirmed", "reason": "allergist confirmed it"}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{fixed}");
    assert_eq!(
        (&fixed["detail"]["verification_status"], &fixed["detail"]["criticality"]),
        (&json!("confirmed"), &json!("unable-to-assess"))
    );
    // a value outside FHIR's list is still refused for a diagnosis
    let (s, out) = add("condition", json!({"text": "X", "verification_status": "diagnosed"})).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
    // and a severity outside FHIR's list for an allergy
    let (s, out) = add("allergy", json!({"substance": "X", "criticality": "severe"})).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{out}");

    for (lang, resolved, suspected, recorded, relapse, recurrence) in [
        (
            "en",
            "confirmed · resolved, date unknown",
            "suspected, not confirmed · inactive",
            "suspected, not confirmed · resolved, date unknown · recorded on ",
            "relapse",
            "recurrence",
        ),
        (
            "es",
            "confirmado · resuelto, fecha desconocida",
            "sospecha, sin confirmar · inactivo",
            "sospecha, sin confirmar · resuelto, fecha desconocida · registrado el ",
            "recaída",
            "recurrente",
        ),
    ] {
        let (s, tl) = get(a, "alex", &format!("/profiles/lucia/timeline?lang={lang}")).await?;
        assert_eq!(s, StatusCode::OK, "{tl}");
        let detail = |title: &str| {
            tl["events"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|e| e["type"] == "diagnosis" && e["title"] == title)
                .map(|e| e["detail"].clone())
        };
        assert_eq!(detail("Bronquitis sintética"), Some(json!(resolved)), "{lang}: {tl}");
        assert_eq!(detail("Asma sintética"), Some(json!(suspected)), "{lang}: {tl}");
        let relapsed = detail("Migraña sintética").unwrap_or_default();
        assert!(
            relapsed.as_str().unwrap_or_default().contains(relapse),
            "{lang}: {relapsed}"
        );
        let recurrent = detail("Dermatitis sintética").unwrap_or_default();
        assert!(
            recurrent.as_str().unwrap_or_default().contains(recurrence),
            "{lang}: {recurrent}"
        );
        let undated = detail("Sinusitis sintética").expect("a diagnosis with no onset or end date still appears");
        assert!(
            undated.as_str().unwrap_or_default().starts_with(recorded),
            "{lang}: {undated}"
        );
    }
    // with the day it ended, the timeline names that day
    let oid = over["id"].as_str().unwrap_or_default();
    let (s, dated) = post(
        a,
        "alex",
        &format!("/profiles/lucia/records/condition/{oid}/correct"),
        merge(
            &over["detail"],
            json!({"abatement": "2019-04-10", "reason": "found the report"}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{dated}");
    let (_, tl) = get(a, "alex", "/profiles/lucia/timeline?lang=en").await?;
    assert!(
        tl["events"].as_array().into_iter().flatten().any(
            |e| e["title"] == "Bronquitis sintética" && e["detail"] == "confirmed · resolved · ended on 2019-04-10"
        ),
        "{tl}"
    );
    Ok(())
}

#[tokio::test]
async fn doctor_confirmation_requires_an_explicit_attestation() -> R {
    let a = app().await?;
    let url = "/profiles/lucia/records/allergy";
    let (status, old) = post(&a, "alex", url, json!({"substance": "Synthetic latex"})).await?;
    assert_eq!(status, StatusCode::CREATED, "{old}");
    assert_eq!(old["detail"]["verification_status"], "confirmed");
    assert_eq!(old["detail"]["doctor_confirmed"], Value::Null);

    let correct_url = format!("{url}/{}/correct", old["id"].as_str().unwrap_or_default());
    let (status, corrected) = post(
        &a,
        "alex",
        &correct_url,
        json!({"substance": "Synthetic latex", "verification_status": "confirmed", "doctor_confirmed": true}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{corrected}");
    assert_eq!(corrected["detail"]["doctor_confirmed"], true);
    let (_, listed) = get(&a, "alex", url).await?;
    assert_eq!(listed["items"][0]["detail"]["doctor_confirmed"], true);

    let next = format!("{url}/{}/correct", corrected["id"].as_str().unwrap_or_default());
    let (status, suspected) = post(
        &a,
        "alex",
        &next,
        json!({"substance": "Synthetic latex", "verification_status": "unconfirmed"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{suspected}");
    assert_eq!(suspected["detail"]["doctor_confirmed"], Value::Null);
    Ok(())
}

#[tokio::test]
async fn a_correction_only_inherits_a_doctor_attestation_for_the_same_identity() -> R {
    let a = app().await?;
    for (kind, field, original, replacement) in [
        ("condition", "text", "Synthetic asthma", "Synthetic type 2 diabetes"),
        ("allergy", "substance", "Synthetic penicillin", "Synthetic latex"),
    ] {
        let url = format!("/profiles/lucia/records/{kind}");
        let body = json!({
            (field): original, "code": "test-one", "code_system": "urn:example:old",
            "verification_status": "confirmed"
        });
        let (status, mut row) = post(&a, "alex", &url, merge(&body, json!({"doctor_confirmed": true}))).await?;
        assert_eq!(status, StatusCode::CREATED, "{row}");
        assert_eq!(row["detail"]["doctor_confirmed"], true);

        for (change, confirmed, scenario) in [
            (json!({"reason": "Updated details"}), true, "unchanged identity"),
            (json!({"code": "test-two"}), false, "changed code"),
            (
                json!({"code_system": "urn:example:new", "doctor_confirmed": true}),
                true,
                "explicit attestation for a replacement",
            ),
            (
                json!({(field): replacement, "code_system": "urn:example:new"}),
                false,
                "changed text",
            ),
            (
                json!({(field): replacement, "code": null, "doctor_confirmed": true}),
                true,
                "explicit attestation after removing the code",
            ),
            (
                json!({(field): replacement, "code": null, "code_system": "urn:example:newer"}),
                false,
                "changed code system",
            ),
        ] {
            let id = row["id"].as_str().expect("created record id");
            let url = format!("{url}/{id}/correct");
            let (status, saved) = post(&a, "alex", &url, merge(&body, change)).await?;
            assert_eq!(status, StatusCode::CREATED, "{kind}, {scenario}: {saved}");
            let stored: bool = sqlx::query_scalar("select doctor_confirmed from src where id = $1")
                .bind(saved["src"].as_str().expect("correction source id"))
                .fetch_one(&a.rt.pool)
                .await?;
            assert_eq!(stored, confirmed, "{kind}, {scenario}");
            assert_eq!(saved["detail"]["doctor_confirmed"].as_bool(), confirmed.then_some(true));
            row = saved;
        }
    }
    Ok(())
}

#[tokio::test]
async fn manual_status_codes_are_checked_and_legacy_codes_can_be_kept() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record};

    let a = app().await?;
    let condition = "/profiles/lucia/records/condition";
    let allergy = "/profiles/lucia/records/allergy";
    for (url, body) in [
        (
            condition,
            json!({"text": "Synthetic eczema", "clinical_status": "legacy"}),
        ),
        (
            condition,
            json!({"text": "Synthetic eczema", "verification_status": "legacy"}),
        ),
        (
            allergy,
            json!({"substance": "Synthetic latex", "clinical_status": "legacy"}),
        ),
        (
            allergy,
            json!({"substance": "Synthetic latex", "verification_status": "legacy"}),
        ),
    ] {
        let (status, out) = post(&a, "alex", url, body).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
    }

    let old = RecordIn::from_json(
        "allergy",
        json!({"profile_id": a.family.profile("lucia"), "substance": "Synthetic latex",
               "clinical_status": "legacy", "verification_status": "doctor-confirmed"}),
    )?;
    let mut conn = a.rt.pool.acquire().await?;
    let id = add_record(
        &mut conn,
        &old,
        &SrcRef::New(SrcIn::manual(None)),
        RecordOptions::new("person"),
    )
    .await?
    .id;
    drop(conn);
    let url = format!("{allergy}/{id}/correct");
    let (status, refused) = post(
        &a,
        "alex",
        &url,
        json!({"substance": "Synthetic latex", "verification_status": "another-legacy"}),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let (status, saved) = post(
        &a,
        "alex",
        &url,
        json!({"substance": "Synthetic latex corrected", "verification_status": "doctor-confirmed"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(saved["detail"]["verification_status"], "doctor-confirmed");
    assert_eq!(saved["detail"]["doctor_confirmed"], Value::Null);
    assert_eq!(saved["detail"]["clinical_status"], "legacy");
    Ok(())
}

#[tokio::test]
async fn manual_observation_retains_exact_time_offset_and_distinguishes_date_only() -> R {
    use chrono::NaiveDate;
    use ownhealth_core::observations::{EffectivePrecision, get_observation};

    let a = app().await?;
    // Exact time with offset crossing UTC midnight keeps the entered local date and offset.
    let (s, timed) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Glucosa",
            "value": "94",
            "unit": "mg/dL",
            "effective_at": "2026-11-06T00:30:00+02:00",
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{timed}");
    let timed_id = Uuid::parse_str(timed["id"].as_str().unwrap_or_default())?;
    let mut tx = a.rt.pool.begin().await?;
    let timed_row = get_observation(&mut tx, timed_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing timed row"))?;
    tx.commit().await?;
    assert_eq!(timed_row.precision(), EffectivePrecision::Exact);
    assert_eq!(timed_row.effective_date, NaiveDate::from_ymd_opt(2026, 11, 6));
    assert_eq!(timed_row.effective_offset_minutes, Some(120));
    assert_eq!(timed_row.fhir["effectiveDateTime"], "2026-11-06T00:30:00+02:00");
    assert_eq!(
        timed_row.effective_at_with_offset().map(|dt| dt.to_rfc3339()),
        Some("2026-11-06T00:30:00+02:00".to_string())
    );

    // Date-only observation via YYYY-MM-DD stores date precision and a distinct dedup key.
    let (s, dated) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Glucosa",
            "value": "94",
            "unit": "mg/dL",
            "effective_at": "2026-11-06",
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{dated}");
    let dated_id = Uuid::parse_str(dated["id"].as_str().unwrap_or_default())?;
    let mut tx = a.rt.pool.begin().await?;
    let dated_row = get_observation(&mut tx, dated_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing dated row"))?;
    tx.commit().await?;
    assert_eq!(dated_row.precision(), EffectivePrecision::Date);
    assert_eq!(dated_row.effective_date, NaiveDate::from_ymd_opt(2026, 11, 6));
    assert_eq!(dated_row.effective_offset_minutes, None);
    assert_eq!(dated_row.fhir["effectiveDateTime"], "2026-11-06");
    assert_eq!(dated_row.dedup_key(), "date:2026-11-06");
    assert_ne!(dated_row.dedup_key(), timed_row.dedup_key());

    // Date-only via explicit `date` field also works, while combining `date` and `effective_at` or
    // asking for `exact` precision on a date-only string is refused.
    let (s, by_date) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Glucosa",
            "value": "95",
            "unit": "mg/dL",
            "date": "2026-11-07",
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{by_date}");
    for bad in [
        json!({"name": "Glucosa", "value": "95", "date": "2026-11-07", "effective_at": "2026-11-07T08:00:00+01:00"}),
        json!({"name": "Glucosa", "value": "95", "effective_at": "2026-11-07", "effective_precision": "exact"}),
        json!({"name": "Glucosa", "value": "95", "date": "2026-11-07", "effective_precision": "exact"}),
    ] {
        let (s, out) = post(&a, "alex", "/profiles/alex/manual-observations", bad.clone()).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad} {out}");
    }
    Ok(())
}

#[tokio::test]
async fn manual_observation_checks_offset_range() -> R {
    let a = app().await?;
    for (offset, expected) in [
        ("-14:00", StatusCode::CREATED),
        ("+14:00", StatusCode::CREATED),
        ("-14:01", StatusCode::UNPROCESSABLE_ENTITY),
        ("+15:00", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let (status, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": "Glucosa",
                "value": "94",
                "unit": "mg/dL",
                "effective_at": format!("2026-11-06T08:00:00{offset}"),
            }),
        )
        .await?;
        assert_eq!(status, expected, "{offset}: {body}");
        if expected == StatusCode::UNPROCESSABLE_ENTITY {
            assert_eq!(body["detail"]["code"], "invalid");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_writer_cannot_target_a_sensitive_version_without_both_scopes() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record};

    let a = app().await?;
    let p = a.family.profile("carmen");
    let mut conn = a.rt.pool.acquire().await?;
    let source = SrcRef::New(SrcIn::manual(None));
    let hidden = add_record(
        &mut conn,
        &RecordIn::from_json(
            "condition",
            json!({"profile_id": p, "text": "Synthetic condition",
            "sensitivity": ["reproductive"]}),
        )?,
        &source,
        RecordOptions::new("person"),
    )
    .await?;
    let hidden_obs = commit_observation(
        &mut conn,
        &ObservationIn::from_json(json!({
            "profile_id": p, "category": "vital-signs", "printed_name": "Synthetic weight",
            "printed_value": "65", "alias_group": "synthetic_weight", "derivation_version": "test",
            "effective_at": "2024-01-01T14:00:00Z", "sensitivity": ["reproductive"]
        }))?,
        &source,
        CommitOptions::new("import"),
    )
    .await?;
    drop(conn);

    let detail = format!("/profiles/carmen/records/condition/{}", hidden.id);
    let (s, response) = get(&a, "alex", &detail).await?;
    assert_eq!(
        (s, &response["detail"]["code"]),
        (StatusCode::NOT_FOUND, &json!("unknown"))
    );
    let (s, _) = post(&a, "alex", &format!("{detail}/correct"), json!({"text": "Edited"})).await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = post(&a, "alex", &format!("{detail}/retract"), json!({"reason": "Example"})).await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = post(
        &a,
        "alex",
        "/profiles/carmen/manual-observations",
        json!({"name": "Synthetic weight", "value": "66", "date": "2024-01-01", "corrects": hidden_obs.id}),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);

    Ok(())
}

#[tokio::test]
async fn correcting_an_imported_observation_keeps_its_evidence() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation, get_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let p = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    let source = SrcIn {
        import_ref: Some("synthetic-import".into()),
        ..SrcIn::new("fhir_import")
    };
    let original = commit_observation(
        &mut conn,
        &ObservationIn::from_json(json!({
            "profile_id": p, "category": "vital-signs", "printed_name": "Synthetic weight",
            "printed_value": "65", "alias_group": "synthetic_weight", "derivation_version": "test",
            "effective_at": "2024-01-01T14:00:00Z", "sensitivity": ["reproductive"],
            "report_key": "synthetic-report"
        }))?,
        &SrcRef::New(source),
        CommitOptions::new("import"),
    )
    .await?;
    drop(conn);
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Synthetic weight", "value": "66", "date": "2024-01-01",
               "corrects": original.id, "reason": "typo", "note": "Synthetic measurement note"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let replacement_id = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let row = get_observation(&mut conn, replacement_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing corrected observation"))?;
    assert_eq!(row.category, "vital-signs");
    assert_eq!(row.source_kind, "clinical");
    assert_eq!(row.report_key.as_deref(), Some("synthetic-report"));
    assert_eq!(row.sensitivity, ["reproductive"]);
    assert_ne!(row.src_id, original.src_id);
    let evidence: String = sqlx::query_scalar("select src_id from observation_link where observation_id = $1")
        .bind(replacement_id)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(evidence, original.src_id);
    let sensitivity: Vec<String> = sqlx::query_scalar("select sensitivity from note where src_id = $1")
        .bind(&row.src_id)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(sensitivity, row.sensitivity);
    Ok(())
}

#[tokio::test]
async fn manual_observation_comparators_and_numeric_reference_flags() -> R {
    use ownhealth_core::observations::get_observation;

    let a = app().await?;
    // "<10" against high of 14 -> in range (N), stores value_cmp = "<" and ref_high = 14
    let (s, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic RF",
            "value": "<10",
            "unit": "IU/mL",
            "ref_high": 14,
            "date": "2026-03-01"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let id: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let row = get_observation(&mut conn, id).await?.expect("row");
    assert_eq!(row.printed_value, "<10");
    assert_eq!(row.value_cmp.as_deref(), Some("<"));
    assert_eq!(row.value_num.map(|d| d.to_string()).as_deref(), Some("10"));
    assert_eq!(row.ref_high.map(|d| d.to_string()).as_deref(), Some("14"));
    assert_eq!(row.interpretation.as_deref(), Some("N"));
    drop(conn);

    // Separate value_cmp >= against high of 14 -> H
    let (s, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic RF",
            "value": "18",
            "value_cmp": ">=",
            "unit": "IU/mL",
            "ref_high": "14",
            "date": "2026-03-02"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let id2: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let row2 = get_observation(&mut conn, id2).await?.expect("row2");
    assert_eq!(row2.printed_value, ">=18");
    assert_eq!(row2.value_cmp.as_deref(), Some(">="));
    assert_eq!(row2.interpretation.as_deref(), Some("H"));
    drop(conn);

    // "<10" against low=12..high=20 -> L
    let (s, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic Ferritin",
            "value": "<10",
            "unit": "ng/mL",
            "ref_low": 12,
            "ref_high": 20,
            "date": "2026-03-03"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let id3: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let row3 = get_observation(&mut conn, id3).await?.expect("row3");
    assert_eq!(row3.interpretation.as_deref(), Some("L"));
    drop(conn);

    // Plain numeric values with ref_low and ref_high -> L, N, H
    for (val, want) in [("65", "L"), ("95", "N"), ("125", "H")] {
        let (s, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": "Synthetic Marker",
                "value": val,
                "unit": "mg/dL",
                "ref_low": 70,
                "ref_high": 110,
                "date": "2026-03-04"
            }),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{body}");
        let oid: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
        let mut conn = a.rt.pool.acquire().await?;
        let r = get_observation(&mut conn, oid).await?.expect("r");
        assert_eq!(r.interpretation.as_deref(), Some(want), "val={val}");
    }

    // Observations and trend expose comparator and flag
    let (s, obs) = get(&a, "alex", "/profiles/alex/observations?q=Synthetic%20RF").await?;
    assert_eq!(s, StatusCode::OK, "{obs}");
    let items = obs["items"].as_array().expect("items");
    assert!(
        items
            .iter()
            .any(|i| i["comparator"] == "<" && i["interpretation"] == "N"),
        "{obs}"
    );
    assert!(
        items
            .iter()
            .any(|i| i["comparator"] == ">=" && i["interpretation"] == "H"),
        "{obs}"
    );

    let group = items[0]["alias_group"].as_str().expect("group");
    let (s, tr) = get(&a, "alex", &format!("/profiles/alex/trend?code={group}")).await?;
    assert_eq!(s, StatusCode::OK, "{tr}");
    let pts = tr["points"].as_array().expect("points");
    assert_eq!(pts.len(), 2, "{tr}");
    assert_eq!(pts[0]["comparator"], "<");
    assert_eq!(pts[0]["flag"], "N");
    assert_eq!(pts[1]["comparator"], ">=");
    assert_eq!(pts[1]["flag"], "H");
    Ok(())
}

#[tokio::test]
async fn manual_observation_qualitative_and_titre_results() -> R {
    use ownhealth_core::observations::get_observation;

    let a = app().await?;
    // Qualitative negative in Spanish with text range -> N, no numeric value, no unit
    let (s, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic ANA",
            "value": "Negativo",
            "unit": "mg/dL",
            "ref_text": "Negativo",
            "date": "2026-03-01"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let id1: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let r1 = get_observation(&mut conn, id1).await?.expect("r1");
    assert_eq!(r1.value_num, None);
    assert_eq!(r1.value_canonical, None);
    assert_eq!(r1.unit_canonical, None);
    assert_eq!(r1.value_text.as_deref(), Some("Negativo"));
    assert_eq!(r1.interpretation.as_deref(), Some("N"));
    drop(conn);

    // Titre 1/160 against <1/80 -> A, no numeric value
    let (s, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic ANA",
            "value": "1/160",
            "ref_text": "<1/80",
            "date": "2026-03-05"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let id2: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let r2 = get_observation(&mut conn, id2).await?.expect("r2");
    assert_eq!(r2.value_num, None);
    assert_eq!(r2.value_text.as_deref(), Some("1/160"));
    assert_eq!(r2.interpretation.as_deref(), Some("A"));
    drop(conn);

    // Titre <1/80 against <1/80 -> N, with comparator "<"
    let (s, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic ANA",
            "value": "<1/80",
            "ref_text": "<1/80",
            "date": "2026-03-06"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let id3: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let r3 = get_observation(&mut conn, id3).await?.expect("r3");
    assert_eq!(r3.value_num, None);
    assert_eq!(r3.value_cmp.as_deref(), Some("<"));
    assert_eq!(r3.interpretation.as_deref(), Some("N"));
    drop(conn);

    // Multilingual qualitative values (ca, fr, de, it, pt)
    for (val, ref_t, want) in [
        ("Negatiu", "Negatiu", "N"),
        ("Négatif", "Négatif", "N"),
        ("Positiv", "Negativ", "A"),
        ("Non rilevato", "Negativo", "N"),
        ("Não detetado", "Negativo", "N"),
    ] {
        let (s, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": "Synthetic Qual",
                "value": val,
                "ref_text": ref_t,
                "date": "2026-03-07"
            }),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "val={val}: {body}");
        let oid: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
        let mut conn = a.rt.pool.acquire().await?;
        let r = get_observation(&mut conn, oid).await?.expect("r");
        assert_eq!(r.value_num, None, "val={val}");
        assert_eq!(r.interpretation.as_deref(), Some(want), "val={val}");
    }

    // Trend view returns text points with value: null (never 0)
    let group = body["alias_group"].as_str().expect("group");
    let _ = group;
    let (s, obs) = get(&a, "alex", "/profiles/alex/observations?q=Synthetic%20ANA").await?;
    assert_eq!(s, StatusCode::OK, "{obs}");
    let ana_group = obs["items"][0]["alias_group"].as_str().expect("ana_group");
    let (s, tr) = get(&a, "alex", &format!("/profiles/alex/trend?code={ana_group}")).await?;
    assert_eq!(s, StatusCode::OK, "{tr}");
    let pts = tr["points"].as_array().expect("points");
    assert_eq!(pts.len(), 3, "{tr}");
    assert!(
        pts.iter().all(|p| p.get("value") == Some(&Value::Null)),
        "text results must not be plotted as 0: {tr}"
    );
    assert_eq!(pts[0]["printed"], "Negativo");
    assert_eq!(pts[0]["flag"], "N");
    assert_eq!(pts[1]["printed"], "1/160");
    assert_eq!(pts[1]["flag"], "A");
    assert_eq!(pts[2]["printed"], "<1/80");
    assert_eq!(pts[2]["flag"], "N");
    Ok(())
}

#[tokio::test]
async fn an_explicit_comparator_cannot_override_an_exact_titre() -> R {
    let a = app().await?;
    for comparator in ["<", "<="] {
        let (status, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": "Synthetic ANA", "value": "=1/80", "value_cmp": comparator,
                "ref_text": "<1/80", "date": "2026-03-01"
            }),
        )
        .await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Synthetic ANA", "value": "=1/80", "ref_text": "<1/80", "date": "2026-03-01"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let row = get_observation(&mut conn, id).await?.expect("exact titre");
    assert_eq!(row.printed_value, "=1/80");
    assert_eq!(row.value_cmp, None);
    assert_eq!(row.interpretation.as_deref(), Some("A"));
    Ok(())
}

#[tokio::test]
async fn rederive_keeps_an_exclusive_leading_decimal_cutoff() -> R {
    let a = app().await?;
    for (value, reference) in [("0.5", "<.5"), ("1.234", "<1,234")] {
        let (status, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": "Synthetic marker", "value": value, "unit": "mg/dL",
                "ref_text": reference, "date": "2026-03-01"
            }),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_value(body["id"].clone())?;
        let mut conn = a.rt.pool.acquire().await?;
        let row = get_observation(&mut conn, id).await?.expect("original");
        assert_eq!(row.interpretation.as_deref(), Some("H"));
    }
    let mut tx = a.rt.pool.begin().await?;
    assert_eq!(
        ownhealth_normalize::rederive(&mut tx, Some(a.family.profile("alex")), None).await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn corrections_keep_an_imported_exclusive_cutoff() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_normalize::{RowIn, normalize_row};
    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let user_id = a.family.user("alex");
    let effective_at = chrono::DateTime::parse_from_rfc3339("2026-03-01T00:00:00Z")?;
    let mut conn = a.rt.pool.acquire().await?;
    let imported = normalize_row(
        &mut conn,
        &RowIn {
            profile_id,
            effective_at,
            effective_precision: Default::default(),
            printed_name: "Synthetic marker",
            printed_value: "4",
            printed_unit: Some("mg/dL"),
            printed_range: Some("Adultos: <5"),
            printed_flag: None,
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?
    .observation;
    assert_eq!(imported.ref_high, Some(5.into()));
    assert_eq!(imported.interpretation.as_deref(), Some("N"));
    let src = SrcRef::New(SrcIn::manual(Some(user_id)));
    let original = commit_observation(&mut conn, &imported, &src, CommitOptions::new("person")).await?;
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic marker", "value": "5", "unit": "mg/dL", "date": "2026-03-01",
            "corrects": original.id, "reason": "Synthetic correction"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_value(body["id"].clone())?;
    let corrected = get_observation(&mut conn, id).await?.expect("HTTP correction");
    assert_eq!(corrected.printed_ref_range.as_deref(), Some("Adultos: <5"));
    assert_eq!(corrected.ref_high, imported.ref_high);
    assert_eq!(corrected.ref_applies, imported.ref_applies);
    assert_eq!(corrected.interpretation.as_deref(), Some("H"));
    Ok(())
}

#[tokio::test]
async fn corrections_keep_the_selected_imported_text_range() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_normalize::{RowIn, normalize_row};

    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let effective_at = chrono::DateTime::parse_from_rfc3339("2026-03-01T00:00:00Z")?;
    let mut conn = a.rt.pool.acquire().await?;
    for (name, range, original_value, value) in [
        ("Synthetic titre", "Niños: <1/40 Adultos: <1/80", "1/80", "1/40"),
        (
            "Synthetic qualitative result",
            "Niños: Positivo Adultos: Negativo",
            "Positivo",
            "Negativo",
        ),
    ] {
        let imported = normalize_row(
            &mut conn,
            &RowIn {
                profile_id,
                effective_at,
                effective_precision: Default::default(),
                printed_name: name,
                printed_value: original_value,
                printed_unit: None,
                printed_range: Some(range),
                printed_flag: None,
                lang: "es",
                specimen: None,
                provider: None,
                loinc: None,
                method: None,
                document_id: None,
            },
        )
        .await?
        .observation;
        assert_eq!(imported.ref_applies, Some(json!({"age_min": 18})));
        let original = commit_observation(
            &mut conn,
            &imported,
            &SrcRef::New(SrcIn {
                import_ref: Some(format!("synthetic-import:{name}")),
                ..SrcIn::new("fhir_import")
            }),
            CommitOptions::new("import"),
        )
        .await?;
        let (status, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": name, "value": value, "date": "2026-03-01",
                "corrects": original.id, "reason": "Synthetic correction"
            }),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_value(body["id"].clone())?;
        let corrected = get_observation(&mut conn, id).await?.expect("HTTP correction");
        assert_eq!(corrected.interpretation.as_deref(), Some("N"), "{name}");
        assert_eq!(corrected.ref_applies, imported.ref_applies, "{name}");
        assert_eq!(corrected.printed_ref_range.as_deref(), Some(range), "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn an_age_qualified_text_range_judges_a_titre_by_its_code() -> R {
    use ownhealth_normalize::{RowIn, normalize_row};

    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let effective_at = chrono::DateTime::parse_from_rfc3339("2026-03-01T00:00:00Z")?;
    let mut conn = a.rt.pool.acquire().await?;
    for (adult_range, value, want) in [
        ("Negative", "Negativo 1/40", "N"),
        ("Negative", "1/160", "A"),
        ("Not detected", "Negative 1/40", "N"),
        ("Not detected", "Positive 1/160", "A"),
        ("Trace", "Negative 1/40", "A"),
    ] {
        let range = format!("18-65 years: {adult_range}; under 18 years: Positive");
        let o = normalize_row(
            &mut conn,
            &RowIn {
                profile_id,
                effective_at,
                effective_precision: Default::default(),
                printed_name: "Synthetic titre",
                printed_value: value,
                printed_unit: None,
                printed_range: Some(&range),
                printed_flag: None,
                lang: "en",
                specimen: None,
                provider: None,
                loinc: None,
                method: None,
                document_id: None,
            },
        )
        .await?
        .observation;
        assert_eq!(o.ref_applies, Some(json!({"age_min": 18, "age_max": 65})), "{value}");
        assert_eq!(o.interpretation.as_deref(), Some(want), "{value}");
    }
    Ok(())
}

#[tokio::test]
async fn a_correction_leaves_an_ambiguous_imported_range_uninterpreted() -> R {
    check_imported_titre_correction("<1/80; <1/160", "1/100", None).await
}

#[tokio::test]
async fn a_correction_accepts_agreeing_imported_ranges() -> R {
    check_imported_titre_correction("<1/80; <1/80", "1/40", Some("N")).await
}

#[tokio::test]
async fn a_correction_keeps_conflicting_qualified_ranges_uninterpreted() -> R {
    check_imported_titre_correction("18-65 years: <1/80; 21-60 years: <1/160; <1/320", "1/100", None).await
}

async fn check_imported_titre_correction(range: &str, value: &str, want: Option<&str>) -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_normalize::{RowIn, normalize_row};

    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let effective_at = chrono::DateTime::parse_from_rfc3339("2026-03-01T00:00:00Z")?;
    let mut conn = a.rt.pool.acquire().await?;
    let imported = normalize_row(
        &mut conn,
        &RowIn {
            profile_id,
            effective_at,
            effective_precision: Default::default(),
            printed_name: "Synthetic titre",
            printed_value: "1/40",
            printed_unit: None,
            printed_range: Some(range),
            printed_flag: None,
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?
    .observation;
    assert_eq!(imported.ref_applies, None);
    assert_eq!(imported.interpretation.as_deref(), want, "{range} at import");
    let original = commit_observation(
        &mut conn,
        &imported,
        &SrcRef::New(SrcIn {
            import_ref: Some("synthetic-import:ambiguous-titre".into()),
            ..SrcIn::new("fhir_import")
        }),
        CommitOptions::new("import"),
    )
    .await?;
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic titre", "value": value, "date": "2026-03-01",
            "corrects": original.id, "reason": "Synthetic correction"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_value(body["id"].clone())?;
    let corrected = get_observation(&mut conn, id).await?.expect("HTTP correction");
    assert_eq!(corrected.printed_ref_range.as_deref(), Some(range));
    assert_eq!(corrected.interpretation.as_deref(), want, "{range} after correction");
    let mut tx = a.rt.pool.begin().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(profile_id), None).await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_hand_correction_reads_a_stored_bound_like_rederive() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    sqlx::query("update app_user set locale = 'es' where id = $1")
        .bind(a.family.user("alex"))
        .execute(&mut *conn)
        .await?;
    // no document, so no document language: the stored bound 1234 is the English reading of "<1,234"
    let original = commit_observation(
        &mut conn,
        &ObservationIn::from_json(json!({
            "profile_id": profile_id, "category": "laboratory", "source_kind": "clinical",
            "printed_name": "Synthetic marker", "printed_value": "1000", "value_num": "1000",
            "alias_group": "synthetic", "derivation_version": "test",
            "effective_at": "2026-03-01T00:00:00Z", "printed_ref_range": "<1,234", "ref_high": "1234",
            "interpretation": "N"
        }))?,
        &SrcRef::New(SrcIn {
            import_ref: Some("synthetic-import:exclusive-bound".into()),
            ..SrcIn::new("fhir_import")
        }),
        CommitOptions::new("import"),
    )
    .await?;
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic marker", "value": "1234", "date": "2026-03-01",
            "corrects": original.id, "reason": "Synthetic correction"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_value(body["id"].clone())?;
    let corrected = get_observation(&mut conn, id).await?.expect("HTTP correction");
    // "<1,234" excludes its bound, so 1234 is high, as rederive and MCP corrections read it
    assert_eq!(corrected.interpretation.as_deref(), Some("H"));
    let mut tx = a.rt.pool.begin().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(profile_id), None).await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_hand_correction_that_clears_the_unit_reads_the_bound_like_rederive() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    sqlx::query("update app_user set locale = 'es' where id = $1")
        .bind(a.family.user("alex"))
        .execute(&mut *conn)
        .await?;
    let document: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, language) \
         values ($1, $2, $3, 'informe.pdf', 'application/pdf', 10, 'lab_report', 'es') returning id",
    )
    .bind(a.family.household_id)
    .bind(profile_id)
    .bind(vec![7u8; 32])
    .fetch_one(&mut *conn)
    .await?;
    // settle the seeded rows first, so the count below is about this correction only
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(profile_id), None).await?;
    tx.commit().await?;
    // in a Spanish report with a count unit, "<1.234" is "<1234": 1234 is high
    let original = commit_observation(
        &mut conn,
        &ObservationIn::from_json(json!({
            "profile_id": profile_id, "category": "laboratory", "source_kind": "clinical",
            "document_id": document, "printed_name": "Synthetic count", "printed_value": "1234",
            "value_num": "1234", "printed_unit": "/uL", "alias_group": "synthetic",
            "derivation_version": "test", "effective_at": "2026-03-01T00:00:00Z",
            "printed_ref_range": "<1.234", "ref_high": "1234", "interpretation": "H"
        }))?,
        &SrcRef::New(SrcIn {
            import_ref: Some("synthetic-import:count-bound".into()),
            ..SrcIn::new("fhir_import")
        }),
        CommitOptions::new("import"),
    )
    .await?;
    // no unit in the correction: the stored bound keeps the operator rederive gives it
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic count", "value": "1234", "date": "2026-03-01",
            "corrects": original.id, "reason": "Synthetic correction"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_value(body["id"].clone())?;
    let corrected = get_observation(&mut conn, id).await?.expect("HTTP correction");
    assert_eq!(corrected.printed_unit, None);
    assert_eq!(corrected.interpretation.as_deref(), Some("H"));
    let mut tx = a.rt.pool.begin().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(profile_id), None).await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_hand_correction_reads_a_stored_bound_in_the_row_language_first() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    sqlx::query("update app_user set locale = 'en' where id = $1")
        .bind(a.family.user("alex"))
        .execute(&mut *conn)
        .await?;
    // in English the stored bound 1234 is "<=1234", inclusive; a Spanish count reading of "<1.234"
    // would make it exclusive
    let original = commit_observation(
        &mut conn,
        &ObservationIn::from_json(json!({
            "profile_id": profile_id, "category": "laboratory", "source_kind": "clinical",
            "printed_name": "Synthetic count", "printed_value": "1000", "value_num": "1000",
            "printed_unit": "cells/uL", "alias_group": "synthetic", "derivation_version": "test",
            "effective_at": "2026-03-01T00:00:00Z", "printed_ref_range": "<1.234; <=1234",
            "ref_high": "1234", "interpretation": "N"
        }))?,
        &SrcRef::New(SrcIn {
            import_ref: Some("synthetic-import:row-language".into()),
            ..SrcIn::new("fhir_import")
        }),
        CommitOptions::new("import"),
    )
    .await?;
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic count", "value": "1234", "unit": "cells/uL", "date": "2026-03-01",
            "corrects": original.id, "reason": "Synthetic correction"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_value(body["id"].clone())?;
    let corrected = get_observation(&mut conn, id).await?.expect("HTTP correction");
    assert_eq!(corrected.interpretation.as_deref(), Some("N"));
    Ok(())
}

#[tokio::test]
async fn structured_writer_corrections_keep_the_previous_range() -> R {
    use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation};
    let a = app().await?;
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic marker", "value": "4", "unit": "mg/dL",
            "ref_text": "<5", "date": "2026-03-01"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let corrected = add_manual_observation(
        &mut conn,
        &ManualObservation {
            profile_id: a.family.profile("alex"),
            user_id: a.family.user("alex"),
            name: "Synthetic marker",
            value: "5",
            unit: Some("mg/dL"),
            effective_at: chrono::DateTime::parse_from_rfc3339("2026-03-01T00:00:00Z")?,
            note: None,
            category: None,
            loinc: None,
            value_code: None,
            corrects: Some(id),
            reason: Some("Synthetic correction"),
        },
    )
    .await?;
    let row = get_observation(&mut conn, corrected.id)
        .await?
        .expect("structured correction");
    assert_eq!(row.printed_ref_range.as_deref(), Some("<5"));
    assert_eq!(row.ref_high, Some(5.into()));
    assert_eq!(row.interpretation.as_deref(), Some("H"));
    Ok(())
}

#[tokio::test]
async fn manual_observation_rejects_nonsense_values_and_ranges() -> R {
    let a = app().await?;
    let cases = [
        json!({"name": "X", "value": "nonsense_abc", "date": "2026-03-01"}),
        json!({"name": "X", "value": "1/0", "date": "2026-03-01"}),
        json!({"name": "X", "value": "Negativo", "value_cmp": "<", "date": "2026-03-01"}),
        json!({"name": "X", "value": "<10", "value_cmp": ">", "date": "2026-03-01"}),
        json!({"name": "X", "value": "10", "value_cmp": "==", "date": "2026-03-01"}),
        json!({"name": "X", "value": "10", "ref_low": 20, "ref_high": 10, "date": "2026-03-01"}),
        json!({"name": "X", "value": "10", "ref_high": 14, "ref_text": "Negativo", "date": "2026-03-01"}),
        json!({"name": "X", "value": "Negativo", "ref_high": 14, "date": "2026-03-01"}),
        json!({"name": "X", "value": "Negativo", "ref_text": "gibberish_range", "date": "2026-03-01"}),
    ];
    for bad in cases {
        let (s, out) = post(&a, "alex", "/profiles/alex/manual-observations", bad.clone()).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "expected 422 for {bad}, got {out}");
    }
    Ok(())
}

#[tokio::test]
async fn manual_observation_exact_decimal_never_uses_thousands_heuristics() -> R {
    let a = app().await?;
    // Ensure alex's user locale is es (Spanish count units read "1.234" as 1234 in PDF reports,
    // but manual entry must NEVER apply lab-report thousands-separator heuristics).
    sqlx::query("update app_user set locale = 'es' where id = $1")
        .bind(a.family.user("alex"))
        .execute(&a.rt.pool)
        .await?;
    for (raw, day) in [("1,234", "2026-03-01"), ("1.234", "2026-03-02")] {
        let (s, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": "Leucocitos",
                "value": raw,
                "unit": "10*3/uL",
                "ref_high": "2",
                "date": day
            }),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "raw={raw}: {body}");
        let oid: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
        let mut conn = a.rt.pool.acquire().await?;
        let r = ownhealth_core::observations::get_observation(&mut conn, oid)
            .await?
            .expect("row");
        assert_eq!(r.value_num, Some(rust_decimal::Decimal::new(1234, 3)), "raw={raw}");
        assert_eq!(r.interpretation.as_deref(), Some("N"), "raw={raw} should be N, not H");
    }

    // 30-digit integer passes f64 but exceeds Decimal precision -> must be rejected with 422
    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Leucocitos",
            "value": "123456789012345678901234567890",
            "unit": "10*3/uL",
            "date": "2026-03-03"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "30-digit int must be 422: {out}");
    Ok(())
}

#[tokio::test]
async fn manual_observation_anchored_range_and_correction_preserves_stored_range() -> R {
    let a = app().await?;
    // "<.5" accepted (exclusive high 0.5)
    let (s, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "PCR sintética",
            "value": "0.3",
            "unit": "mg/dL",
            "ref_text": "<.5",
            "date": "2026-03-01"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let oid: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let r = ownhealth_core::observations::get_observation(&mut conn, oid)
        .await?
        .expect("row");
    assert_eq!(r.ref_high, Some(rust_decimal::Decimal::new(5, 1)));
    assert_eq!(r.interpretation.as_deref(), Some("N"));

    // "junk <14" rejected, "Negativo" with numeric ref_text "3-9" rejected, decimal-comma bound order rejected
    for bad in [
        json!({"name": "X", "value": "10", "ref_text": "junk <14", "date": "2026-03-01"}),
        json!({"name": "X", "value": "Negativo", "ref_text": "3-9", "date": "2026-03-01"}),
        json!({"name": "X", "value": "10", "ref_low": "2,5", "ref_high": "1,5", "date": "2026-03-01"}),
    ] {
        let (s, out) = post(&a, "alex", "/profiles/alex/manual-observations", bad.clone()).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "expected 422 for {bad}: {out}");
    }

    // Correction omitting range preserves stored numeric ref_high 1.234 (never reparsed to 1234)
    let (s, orig) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Leucocitos",
            "value": "1.1",
            "unit": "10*3/uL",
            "ref_high": "1.234",
            "date": "2026-03-05"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{orig}");
    let orig_id = orig["id"].as_str().expect("id");
    let (s, corr) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Leucocitos",
            "value": "1.2",
            "unit": "10*3/uL",
            "date": "2026-03-05",
            "corrects": orig_id,
            "reason": "typo"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{corr}");
    let corr_id: uuid::Uuid = serde_json::from_value(corr["id"].clone())?;
    let corr_row = ownhealth_core::observations::get_observation(&mut conn, corr_id)
        .await?
        .expect("corr_row");
    assert_eq!(corr_row.ref_high, Some(rust_decimal::Decimal::new(1234, 3)));
    assert_eq!(corr_row.interpretation.as_deref(), Some("N"));
    Ok(())
}

#[tokio::test]
async fn titre_lower_bounds_rederive_and_second_writer_parity() -> R {
    let a = app().await?;
    // 1/160 against >=1/80 -> N; 1/40 against >=1/80 -> A
    for (val, want, day) in [("1/160", "N", "2026-03-01"), ("1/40", "A", "2026-03-02")] {
        let (s, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": "Anticuerpo sintético protector",
                "value": val,
                "ref_text": ">=1/80",
                "date": day
            }),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{body}");
        let oid: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
        let mut conn = a.rt.pool.acquire().await?;
        let r = ownhealth_core::observations::get_observation(&mut conn, oid)
            .await?
            .expect("row");
        assert_eq!(r.interpretation.as_deref(), Some(want));
        assert_eq!(r.printed_unit, None);
        assert_eq!(r.unit_ucum, None);
    }

    // Unmapped manual titre row with saved A flag keeps A after rederive
    let (s, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "ANA sintético rederive",
            "value": "1/160",
            "ref_text": "<1/80",
            "date": "2026-03-03"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let oid: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let before = ownhealth_core::observations::get_observation(&mut conn, oid)
        .await?
        .expect("before");
    assert_eq!(before.interpretation.as_deref(), Some("A"));
    let changed = ownhealth_normalize::rederive(&mut conn, Some(before.profile_id), None).await?;
    assert_eq!(
        changed, 0,
        "rederive must not drop the saved A flag on an unmapped titre row"
    );
    let after: Option<String> = sqlx::query_scalar(
        "select interpretation from observation where profile_id = $1 and alias_group = $2 and status = 'current'",
    )
    .bind(before.profile_id)
    .bind(&before.alias_group)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(
        after.as_deref(),
        Some("A"),
        "rederive must preserve A flag on unmapped titre row"
    );

    // Second manual writer (add_manual_observation) matches HTTP route: value_text populated for titre,
    // unit stripped for Negativo
    let user_id: uuid::Uuid = sqlx::query_scalar("select id from app_user limit 1")
        .fetch_one(&mut *conn)
        .await?;
    // This writer leaves precision unspecified. A non-midnight time identifies the same timed draw.
    let eff = chrono::DateTime::parse_from_rfc3339("2026-03-04T09:00:00Z")?;
    let c_titre = ownhealth_ingest_structured::manual::add_manual_observation(
        &mut conn,
        &ownhealth_ingest_structured::manual::ManualObservation {
            profile_id: before.profile_id,
            user_id,
            name: "ANA sintético writer2",
            value: "1/160",
            unit: Some("UI/mL"),
            effective_at: eff,
            note: None,
            category: None,
            loinc: None,
            value_code: None,
            corrects: None,
            reason: None,
        },
    )
    .await?;
    let r_titre = ownhealth_core::observations::get_observation(&mut conn, c_titre.id)
        .await?
        .expect("r_titre");
    assert_eq!(r_titre.value_text.as_deref(), Some("1/160"));
    assert_eq!(r_titre.printed_unit, None);
    assert_eq!(r_titre.unit_ucum, None);

    let c_qual = ownhealth_ingest_structured::manual::add_manual_observation(
        &mut conn,
        &ownhealth_ingest_structured::manual::ManualObservation {
            profile_id: before.profile_id,
            user_id,
            name: "VHC sintético writer2",
            value: "Negativo",
            unit: Some("UI/mL"),
            effective_at: eff,
            note: None,
            category: None,
            loinc: None,
            value_code: None,
            corrects: None,
            reason: None,
        },
    )
    .await?;
    let r_qual = ownhealth_core::observations::get_observation(&mut conn, c_qual.id)
        .await?
        .expect("r_qual");
    assert_eq!(r_qual.value_text.as_deref(), Some("Negativo"));
    assert_eq!(r_qual.printed_unit, None);
    assert_eq!(r_qual.unit_ucum, None);

    // Cross-source dedup matches 1:160 against 1/160 semantically, and refuses merging <10 with 10
    let mut obs_colon = ownhealth_ingest_structured::manual::prepare_manual_observation(
        &mut conn,
        &ownhealth_ingest_structured::manual::ManualBuildIn {
            profile_id: before.profile_id,
            user_id,
            name: "ANA sintético writer2",
            value: "1:160",
            value_cmp: None,
            unit: None,
            ref_low: None,
            ref_high: None,
            ref_text: None,
            effective_at: eff,
            category: None,
            loinc: None,
            value_code: None,
            previous: None,
        },
    )
    .await?;
    obs_colon.alias_group = r_titre.alias_group.clone();
    let m = ownhealth_core::dedup::match_observation(&mut conn, &obs_colon, None, true).await?;
    assert!(
        matches!(m, ownhealth_core::dedup::ObservationMatch::Same { observation_id } if observation_id == r_titre.id),
        "1:160 must match 1/160 semantically, got {m:?}"
    );
    obs_colon.printed_value = "<1:160".into();
    obs_colon.value_cmp = Some("<".into());
    let same_draw = ownhealth_core::dedup::match_observation(&mut conn, &obs_colon, None, true).await?;
    assert!(
        matches!(same_draw, ownhealth_core::dedup::ObservationMatch::Review { reason, .. } if reason == "comparator_differs")
    );
    // The same clock time on the next day is a different draw.
    let exact_time = chrono::DateTime::parse_from_rfc3339("2026-03-05T09:00:00Z")?;
    let exact = ownhealth_ingest_structured::manual::add_manual_observation(
        &mut conn,
        &ownhealth_ingest_structured::manual::ManualObservation {
            profile_id: before.profile_id,
            user_id,
            name: "Timed synthetic antibody",
            value: "1/160",
            unit: None,
            effective_at: eff,
            note: None,
            category: None,
            loinc: None,
            value_code: None,
            corrects: None,
            reason: None,
        },
    )
    .await?;
    let exact = get_observation(&mut conn, exact.id).await?.expect("timed result");
    obs_colon.alias_group = exact.alias_group;
    obs_colon.effective_at = exact_time;
    assert!(matches!(
        ownhealth_core::dedup::match_observation(&mut conn, &obs_colon, None, true).await?,
        ownhealth_core::dedup::ObservationMatch::New
    ));
    Ok(())
}

#[tokio::test]
async fn mixed_trend_and_undecidable_comparator_rules_agree() -> R {
    let a = app().await?;
    for (val, unit, day) in [
        ("100", Some("mg/dL"), "2026-03-01"),
        ("101", Some("mg/dL"), "2026-03-02"),
        ("102", Some("mg/dL"), "2026-03-03"),
        ("103", Some("mg/dL"), "2026-03-04"),
        ("Negativo", None, "2026-03-05"),
        ("104", Some("mg/dL"), "2026-03-06"),
    ] {
        let (status, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": "LDL cholesterol", "loinc": "13457-7",
                "value": val, "unit": unit, "date": day
            }),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["alias_group"], "ldl_c", "{body}");
        let (status, trend) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c").await?;
        assert_eq!(status, StatusCode::OK, "{trend}");
        if val == "103" {
            assert_eq!(trend["stats"]["baseline"]["n"], 3, "{trend}");
            assert_eq!(trend["stats"]["baseline"]["set_point"], 101.0, "{trend}");
            assert!(trend["stats"]["last_vs_previous_pct"].is_number(), "{trend}");
        } else if val == "Negativo" {
            // present and null, not just absent
            assert_eq!(
                trend["stats"].get("last_vs_previous_pct"),
                Some(&Value::Null),
                "{trend}"
            );
            assert!(trend["stats"]["baseline"].is_null(), "{trend}");
        } else if val == "104" {
            assert_eq!(trend["stats"]["last_vs_previous_pct"], 1.0, "{trend}");
            assert_eq!(trend["stats"]["baseline"]["n"], 4, "{trend}");
        }
    }

    // 2. Undecidable comparator "<=6" against 3-9 on a mapped analyte (tsh) -> no flag and no assessed chart point
    let (s, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "TSH",
            "value": "<=6",
            "unit": "mIU/L",
            "ref_low": "3",
            "ref_high": "9",
            "date": "2026-03-10"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let oid: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
    let mut conn = a.rt.pool.acquire().await?;
    let r = ownhealth_core::observations::get_observation(&mut conn, oid)
        .await?
        .expect("tsh row");
    assert_eq!(r.interpretation, None);
    let st = ownhealth_rules::status_word(
        &mut conn,
        r.profile_id,
        &r.alias_group,
        chrono::NaiveDate::from_ymd_opt(2026, 3, 10).expect("date"),
    )
    .await?;
    assert_eq!(st, "nodata", "undecidable <=6 against 3-9");
    let (s, tr_tsh) = get(&a, "alex", &format!("/profiles/alex/trend?code={}", r.alias_group)).await?;
    assert_eq!(s, StatusCode::OK, "{tr_tsh}");
    let last_pt = tr_tsh["points"].as_array().and_then(|p| p.last()).expect("last pt");
    assert!(last_pt["flag"].is_null(), "{last_pt}");
    assert_eq!(
        last_pt.get("status"),
        Some(&Value::Null),
        "the REST trend must leave this point unassessed: {last_pt}"
    );
    Ok(())
}

#[tokio::test]
async fn censored_ldl_does_not_drive_trend_statistics_or_alerts() -> R {
    let a = app().await?;
    for (value, day) in [
        ("90", "2026-03-01"),
        ("90", "2026-03-02"),
        ("90", "2026-03-03"),
        ("<180", "2026-03-04"),
        ("99", "2026-03-05"),
    ] {
        let (status, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": "LDL cholesterol", "loinc": "13457-7", "unit": "mg/dL",
                "value": value, "date": day
            }),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["alias_group"], "ldl_c", "{body}");
        if value == "<180" || value == "99" {
            let (status, trend) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c").await?;
            assert_eq!(status, StatusCode::OK, "{trend}");
            let stats = &trend["stats"];
            assert!(stats["rcv_pct"].is_number(), "{trend}");
            if value == "<180" {
                assert_eq!(
                    trend["points"].as_array().and_then(|p| p.last()).expect("last")["comparator"],
                    "<"
                );
                assert_eq!(stats["last_vs_previous_pct"], Value::Null, "{trend}");
                assert_eq!(stats["exceeds_rcv"], Value::Null, "{trend}");
                assert_eq!(stats["baseline"], Value::Null, "{trend}");
                let mut conn = a.rt.pool.acquire().await?;
                let day = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")?;
                assert_eq!(
                    ownhealth_rules::status_word(&mut conn, a.family.profile("alex"), "ldl_c", day).await?,
                    "nodata"
                );
            } else {
                assert_eq!(stats["last_vs_previous_pct"], 10.0, "{trend}");
                assert_eq!(stats["exceeds_rcv"], false, "{trend}");
                assert_eq!(stats["baseline"]["n"], 3, "{trend}");
                assert_eq!(stats["baseline"]["set_point"], 90.0, "{trend}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn manual_http_value_limit_counts_the_untrimmed_input() -> R {
    let a = app().await?;
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Synthetic marker", "value": format!("{}5", " ".repeat(100)), "date": "2026-03-01"}),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"][0]["type"], "string_too_long", "{body}");
    Ok(())
}

#[tokio::test]
async fn coded_survey_answers_reject_lab_fields() -> R {
    let a = app().await?;
    let base = json!({"name": "Smoking status", "value": "Never smoked", "value_code": "266919005", "loinc": "72166-2", "date": "2026-03-01"});
    for extra in [
        json!({"value_cmp": "<"}),
        json!({"ref_high": 5}),
        json!({"ref_text": "Negative"}),
    ] {
        let (status, body) = post(&a, "alex", "/profiles/alex/manual-observations", merge(&base, extra)).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    let (status, body) = post(&a, "alex", "/profiles/alex/manual-observations", base).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    Ok(())
}

#[tokio::test]
async fn a_text_result_does_not_assess_the_first_numeric_chart_point() -> R {
    let a = app().await?;
    let mut group = String::new();
    for (value, date) in [("Negativo", "2026-03-01"), ("5", "2026-03-02")] {
        let (status, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({"name": "Synthetic mixed marker", "value": value, "date": date}),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        group = body["alias_group"].as_str().expect("marker group").to_string();
    }
    let (status, trend) = get(&a, "alex", &format!("/profiles/alex/trend?code={group}&window=all")).await?;
    assert_eq!(status, StatusCode::OK, "{trend}");
    assert_eq!(trend["points"][0].get("value"), Some(&Value::Null), "{trend}");
    assert_eq!(trend["points"][1]["value"], 5.0, "{trend}");
    assert_eq!(trend["points"][1].get("status"), Some(&Value::Null), "{trend}");
    Ok(())
}

#[tokio::test]
async fn a_censored_result_does_not_assess_the_first_exact_chart_point() -> R {
    let a = app().await?;
    for (value, date) in [("<180", "2026-03-01"), ("99", "2026-03-02")] {
        let (status, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({"name": "LDL cholesterol", "loinc": "13457-7", "unit": "mg/dL", "value": value, "date": date}),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["alias_group"], "ldl_c", "{body}");
    }
    let (status, trend) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&window=all").await?;
    assert_eq!(status, StatusCode::OK, "{trend}");
    assert_eq!(trend["points"][0]["comparator"], "<", "{trend}");
    assert_eq!(trend["points"][0].get("value"), Some(&json!(180.0)), "{trend}");
    assert_eq!(trend["points"][1]["value"], 99.0, "{trend}");
    // no range, no flag and nothing measured before it: there is nothing to judge it against
    assert_eq!(trend["points"][1].get("status"), Some(&Value::Null), "{trend}");
    Ok(())
}

#[tokio::test]
async fn a_result_before_the_window_makes_the_first_drawn_point_judgeable() -> R {
    let a = app().await?;
    let today = chrono::Local::now().date_naive();
    for (value, days_ago) in [("90", 60), ("140", 5)] {
        let date = (today - chrono::Duration::days(days_ago))
            .format("%Y-%m-%d")
            .to_string();
        let (status, body) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({"name": "LDL cholesterol", "loinc": "13457-7", "unit": "mg/dL", "value": value, "date": date}),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["alias_group"], "ldl_c", "{body}");
    }
    let (status, trend) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&window=P1M").await?;
    assert_eq!(status, StatusCode::OK, "{trend}");
    assert_eq!(trend["points"].as_array().map(Vec::len), Some(1), "{trend}");
    assert_eq!(trend["points"][0]["value"], 140.0, "{trend}");
    // the earlier 90 is outside the window but still measured, so this point is judged against it
    assert!(trend["points"][0]["status"].is_string(), "{trend}");
    Ok(())
}

#[tokio::test]
async fn the_same_result_typed_twice_is_linked_not_stored_again() -> R {
    let a = app().await?;
    let body = json!({
        "name": "Synthetic marker", "value": "4,2", "unit": "mg/dL",
        "effective_at": "2026-03-02T08:30:00+01:00"
    });
    let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    assert!(first.get("linked").is_none(), "{first}");
    let (s, second) = post(&a, "alex", "/profiles/alex/manual-observations", body).await?;
    // nothing new was created: the answer names the stored row
    assert_eq!(s, StatusCode::OK, "{second}");
    let current: i64 = sqlx::query_scalar(
        "select count(*) from observation where profile_id = $1 and printed_name = 'Synthetic marker' and status = 'current'",
    )
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(current, 1, "the second entry is not stored as a copy");
    let first_id: Uuid = serde_json::from_value(first["id"].clone())?;
    let links: Vec<String> = sqlx::query_scalar("select src_id from observation_link where observation_id = $1")
        .bind(first_id)
        .fetch_all(&a.rt.pool)
        .await?;
    assert_eq!(links.len(), 1, "the second entry is cited as one more source");
    assert_ne!(links[0], first["src"].as_str().unwrap_or_default());
    assert_eq!(second["id"], first["id"]);
    assert_eq!(second["linked"], true);
    Ok(())
}

#[tokio::test]
async fn only_a_current_row_of_the_same_precision_takes_a_repeated_entry() -> R {
    let a = app().await?;
    let base = json!({"name": "Synthetic marker", "value": "4,2", "unit": "mg/dL"});
    // a date-only entry is stored at noon UTC: an exact time at that instant is another fact
    let (s, dated) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        merge(&base, json!({"date": "2026-03-02"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{dated}");
    let exact = merge(&base, json!({"effective_at": "2026-03-02T12:00:00+00:00"}));
    let (s, timed) = post(&a, "alex", "/profiles/alex/manual-observations", exact.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{timed}");
    assert!(timed.get("linked").is_none(), "{timed}");
    assert_ne!(timed["id"], dated["id"]);
    // a provisional row is not reused: the typed value is stored as current
    let mut tx = a.rt.pool.begin().await?;
    // rows are immutable; the test bypasses the trigger to plant a provisional row
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update observation set status = 'provisional' where id = $1")
        .bind(serde_json::from_value::<Uuid>(timed["id"].clone())?)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let (s, again) = post(&a, "alex", "/profiles/alex/manual-observations", exact).await?;
    assert_eq!(s, StatusCode::CREATED, "{again}");
    assert!(again.get("linked").is_none(), "{again}");
    assert_eq!(again["status"], "current");
    Ok(())
}

#[tokio::test]
async fn a_repeated_entry_never_reuses_a_row_the_writer_cannot_read() -> R {
    let a = app().await?;
    let body = json!({
        "name": "Synthetic marker", "value": "4,2", "unit": "mg/dL",
        "effective_at": "2026-03-02T08:30:00+01:00"
    });
    let (s, first) = post(&a, "alex", "/profiles/carmen/manual-observations", body.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    // the stored row turns sensitive; alex writes here without read:sensitive
    let mut tx = a.rt.pool.begin().await?;
    // rows are immutable; the test bypasses the trigger to plant a sensitive row
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update observation set sensitivity = '{reproductive}' where id = $1")
        .bind(serde_json::from_value::<Uuid>(first["id"].clone())?)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let (s, second) = post(&a, "alex", "/profiles/carmen/manual-observations", body).await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    assert!(second.get("linked").is_none(), "{second}");
    assert_ne!(second["id"], first["id"]);
    Ok(())
}

async fn current_rows(a: &App, name: &str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from observation where profile_id = $1 and printed_name = $2 and status = 'current'",
    )
    .bind(a.family.profile("alex"))
    .bind(name)
    .fetch_one(&a.rt.pool)
    .await?)
}

#[tokio::test]
async fn a_date_only_result_typed_twice_is_kept_as_two_readings() -> R {
    let a = app().await?;
    // two finger-stick readings on one day with no time typed: without a time they may be two
    // measurements, so neither is folded into the other
    let body = json!({"name": "Synthetic marker", "value": "4,2", "unit": "mg/dL", "date": "2026-03-02"});
    let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let (s, second) = post(&a, "alex", "/profiles/alex/manual-observations", body).await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    assert!(second.get("linked").is_none(), "{second}");
    assert_ne!(second["id"], first["id"]);
    assert_eq!(current_rows(&a, "Synthetic marker").await?, 2);
    Ok(())
}

#[tokio::test]
async fn a_repeated_entry_never_links_to_a_row_from_a_document() -> R {
    let a = app().await?;
    let body = json!({
        "name": "Synthetic marker", "value": "4,2", "unit": "mg/dL",
        "effective_at": "2026-03-02T08:30:00+01:00"
    });
    let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    // the stored row now reads as a hand correction of a document's row: retracting that document
    // retracts the row, so a later hand entry must not depend on it
    let mut tx = a.rt.pool.begin().await?;
    // rows are immutable; the test bypasses the trigger (and the foreign key) to plant the document
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update observation set document_id = $2 where id = $1")
        .bind(serde_json::from_value::<Uuid>(first["id"].clone())?)
        .bind(Uuid::new_v4())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let (s, second) = post(&a, "alex", "/profiles/alex/manual-observations", body).await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    assert!(second.get("linked").is_none(), "{second}");
    assert_ne!(second["id"], first["id"]);
    Ok(())
}

#[tokio::test]
async fn a_repeated_entry_waits_for_an_identical_entry_still_being_saved() -> R {
    let a = app().await?;
    let body = json!({
        "name": "Synthetic marker", "value": "4,2", "unit": "mg/dL",
        "effective_at": "2026-03-02T08:30:00+01:00"
    });
    let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let alias: String = sqlx::query_scalar("select alias_group from observation where id = $1")
        .bind(serde_json::from_value::<Uuid>(first["id"].clone())?)
        .fetch_one(&a.rt.pool)
        .await?;
    // another save of the same entry is still open: it holds the entry's lock
    let mut other = a.rt.pool.begin().await?;
    ownhealth_core::dedup::lock_manual_entry(&mut other, a.family.profile("alex"), &alias).await?;
    let (sent, released) = tokio::join!(post(&a, "alex", "/profiles/alex/manual-observations", body), async {
        // a send that never waits for the open save could store a copy beside it, and fails the test
        let mut waited = false;
        for _ in 0..100 {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and wait_event = 'advisory' and query like '%manual-observation%'",
            )
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting > 0 {
                waited = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        other.commit().await?;
        anyhow::ensure!(
            waited,
            "the entry never waited for the identical entry still being saved"
        );
        anyhow::Ok(())
    });
    released?;
    let (s, second) = sent?;
    assert_eq!(s, StatusCode::OK, "{second}");
    assert_eq!(second["linked"], true, "{second}");
    assert_eq!(current_rows(&a, "Synthetic marker").await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_repeated_result_with_a_typed_range_keeps_its_range() -> R {
    let a = app().await?;
    let body = json!({
        "name": "Synthetic marker", "value": "4,2", "unit": "mg/dL",
        "effective_at": "2026-03-02T08:30:00+01:00"
    });
    let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let ranged = merge(&body, json!({"ref_low": "1", "ref_high": "3"}));
    let (s, second) = post(&a, "alex", "/profiles/alex/manual-observations", ranged).await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    assert!(second.get("linked").is_none(), "{second}");
    assert_ne!(second["id"], first["id"]);
    let (high, interpretation): (Option<String>, Option<String>) =
        sqlx::query_as("select ref_high::text, interpretation from observation where id = $1")
            .bind(serde_json::from_value::<Uuid>(second["id"].clone())?)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(high.as_deref(), Some("3"), "the typed range is stored");
    assert!(interpretation.is_some(), "the value above the range is flagged");
    Ok(())
}

#[tokio::test]
async fn a_note_typed_with_a_repeated_result_attaches_to_the_stored_observation() -> R {
    let a = app().await?;
    let body = json!({
        "name": "Synthetic marker", "value": "4,2", "unit": "mg/dL",
        "effective_at": "2026-03-02T08:30:00+01:00"
    });
    let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let noted = merge(&body, json!({"note": "synthetic fasting note"}));
    let (s, second) = post(&a, "alex", "/profiles/alex/manual-observations", noted).await?;
    assert_eq!(s, StatusCode::OK, "{second}");
    assert_eq!(second["linked"], true, "{second}");
    let attach_to: String = sqlx::query_scalar("select attach_to from note where body = 'synthetic fasting note'")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(
        attach_to,
        first["src"].as_str().unwrap_or_default(),
        "readers find a note by the row's src"
    );
    Ok(())
}

#[tokio::test]
async fn json_number_and_text_bounds_keep_the_same_decimal_digits() -> R {
    let a = app().await?;
    let base = json!({"name": "Synthetic marker", "value": "0,5", "unit": "mg/dL", "date": "2026-03-02"});
    // Short numeric bounds still work.
    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        merge(&base, json!({"ref_high": 3.5})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{out}");
    // Send literal JSON so the test client cannot round before the API sees the number.
    for bound in [
        "0.99999999999999999",
        r#""0.99999999999999999""#,
        "9.9999999999999999e-1",
    ] {
        let body = format!(
            r#"{{"name":"Synthetic marker","value":"0,5","unit":"mg/dL","date":"2026-03-02","ref_high":{bound}}}"#
        );
        let req = Request::post("/profiles/alex/manual-observations")
            .header(header::COOKIE, cookie(&a, "alex").await?)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))?;
        let (s, out) = send(&a, req).await?;
        assert_eq!(s, StatusCode::CREATED, "{bound}: {out}");
        let high: Option<String> = sqlx::query_scalar("select ref_high::text from observation where id = $1")
            .bind(serde_json::from_value::<Uuid>(out["id"].clone())?)
            .fetch_one(&a.rt.pool)
            .await?;
        assert_eq!(high.as_deref(), Some("0.99999999999999999"), "{bound}");
    }
    Ok(())
}

#[tokio::test]
async fn hand_entry_does_not_link_to_a_documentless_agent_entry() -> R {
    let a = app().await?;
    let uri = "/profiles/alex/manual-observations";
    let body = json!({
        "name": "Synthetic marker", "value": "4,2", "unit": "mg/dL",
        "effective_at": "2026-03-02T08:30:00+01:00"
    });
    let (s, first) = post(&a, "alex", uri, body.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update observation set source_kind = 'agent_written' where id = $1")
        .bind(serde_json::from_value::<Uuid>(first["id"].clone())?)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let (s, second) = post(&a, "alex", uri, body).await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    assert_ne!(second["id"], first["id"]);
    Ok(())
}

#[tokio::test]
async fn hand_entry_keeps_a_different_loinc_or_printed_name_in_the_same_group() -> R {
    let a = app().await?;
    let uri = "/profiles/alex/manual-observations";
    let base = json!({
        "name": "Synthetic HDL", "value": "55", "unit": "mg/dL",
        "effective_at": "2026-03-02T08:30:00+01:00", "loinc": "2085-9"
    });
    for (entry, name, code) in [
        (base.clone(), "Synthetic HDL", "2085-9"),
        (merge(&base, json!({"loinc": "14646-4"})), "Synthetic HDL", "14646-4"),
        (
            merge(&base, json!({"name": "Synthetic HDL cholesterol"})),
            "Synthetic HDL cholesterol",
            "2085-9",
        ),
    ] {
        let (s, out) = post(&a, "alex", uri, entry).await?;
        assert_eq!(s, StatusCode::CREATED, "{out}");
        let row: (String, String, String) =
            sqlx::query_as("select alias_group, printed_name, loinc from observation where id = $1")
                .bind(serde_json::from_value::<Uuid>(out["id"].clone())?)
                .fetch_one(&a.rt.pool)
                .await?;
        assert_eq!((&*row.0, &*row.1, &*row.2), ("hdl_c", name, code));
    }
    Ok(())
}

#[tokio::test]
async fn measurement_comments_follow_the_result_across_relinks_and_versions() -> R {
    use ownhealth_core::access::{Principal, effective_permission, scope_set, set_grant};
    use ownhealth_core::notes::note_history;
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::SrcRef;

    let a = app().await?;
    let profile = a.family.profile("alex");
    let reader = Principal::session(a.family.user("sam"), a.family.household_id);
    let mut conn = a.rt.pool.acquire().await?;
    let standalone: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, author_kind, body) values ($1, 'journal', 'person', 'Afternoon walk') returning id",
    )
    .bind(profile)
    .fetch_one(&mut *conn)
    .await?;
    let result = json!({
        "name": "Synthetic marker", "value": "4.2", "unit": "mg/dL",
        "effective_at": "2026-03-02T08:30:00+01:00"
    });
    let save = |note: &str| {
        post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            merge(&result, json!({"note": note})),
        )
    };
    let (s, first) = save("First reading 4.2").await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let (s, second) = save("Repeat reading 4.2").await?;
    assert_eq!(s, StatusCode::OK, "{second}");
    assert_eq!(second["id"], first["id"]);
    assert_eq!(second["linked"], true);
    let src = first["src"].as_str().expect("observation source");
    let (repeat, repeat_src): (Uuid, String) =
        sqlx::query_as("select id, src_id from note where attach_to = $1 and src_id <> $1")
            .bind(src)
            .fetch_one(&mut *conn)
            .await?;
    let (s, corrected) = post(
        &a,
        "alex",
        &format!("/profiles/alex/notes/{repeat}/correct"),
        json!({"kind":"journal", "body":"Confirmed 4.2", "reason":"Checked result"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{corrected}");
    assert_eq!(corrected["attach_to"], src);
    let current: Uuid = serde_json::from_value(corrected["id"].clone())?;
    let current_src = corrected["src"].as_str().expect("correction source");

    for (extra, visible) in [
        (vec![], false),
        (vec!["read:sensitive"], false),
        (vec!["read:labs"], true),
        (vec!["read:labs", "read:sensitive"], true),
    ] {
        let scopes = scope_set(std::iter::once("read:summary").chain(extra));
        set_grant(
            &mut conn,
            a.family.user("sam"),
            profile,
            "caregiver",
            Some(&scopes),
            None,
            None,
        )
        .await?;
        let perm = effective_permission(&mut conn, &reader, profile).await?;
        let (s, list) = get(&a, "sam", "/profiles/alex/notes?kind=journal&lifecycle=all").await?;
        assert_eq!(s, StatusCode::OK, "{list}");
        let items = list["items"].as_array().expect("notes");
        assert!(items.iter().any(|n| n["id"] == json!(standalone)));
        assert_eq!(items.len(), if visible { 4 } else { 1 }, "{scopes:?} {list}");
        let history = note_history(&mut conn, &perm, current).await?;
        assert_eq!(history.len(), if visible { 2 } else { 0 });
        for (id, source, body) in [
            (repeat, repeat_src.as_str(), "Repeat reading 4.2"),
            (current, current_src, "Confirmed 4.2"),
        ] {
            let (s, detail) = get(&a, "sam", &format!("/profiles/alex/notes/{id}")).await?;
            let (ss, citation) = get(&a, "sam", &format!("/sources/{source}")).await?;
            let expected = if visible { StatusCode::OK } else { StatusCode::NOT_FOUND };
            assert_eq!(s, expected, "{detail}");
            assert_eq!(ss, expected, "{citation}");
            if visible {
                assert_eq!(detail["body"], body);
                assert_eq!(detail["attach_to"], src);
            }
        }
    }

    // An existing source can also name a sensitive lab. The notes' own labels are still empty.
    let sensitive = ObservationIn::from_json(json!({
        "profile_id": profile, "category": "laboratory", "source_kind": "self_reported",
        "printed_name": "Synthetic second marker", "printed_value": "7", "alias_group": "synthetic_second",
        "derivation_version": "test", "effective_at": "2026-03-02T08:30:00+01:00",
        "sensitivity": ["mental_health"]
    }))?;
    commit_observation(
        &mut conn,
        &sensitive,
        &SrcRef::Id(src.to_owned()),
        CommitOptions::new("person"),
    )
    .await?;
    let ordinary = scope_set(["read:summary", "read:labs"]);
    set_grant(
        &mut conn,
        a.family.user("sam"),
        profile,
        "caregiver",
        Some(&ordinary),
        None,
        None,
    )
    .await?;
    let (s, list) = get(&a, "sam", "/profiles/alex/notes?kind=journal&lifecycle=all").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().map(Vec::len), Some(1), "{list}");
    assert_eq!(list["items"][0]["id"], json!(standalone));
    let uri = format!("/profiles/alex/notes/{current}");
    assert_eq!(get(&a, "sam", &uri).await?.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&a, "alex", &uri).await?.1["body"], "Confirmed 4.2");
    assert_eq!(
        post(&a, "sam", &format!("{uri}/retract"), json!({"reason":"test"}))
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    // A standalone predecessor remains visible but cannot disclose a newly attached successor.
    let (s, successor) = post(
        &a,
        "alex",
        &format!("/profiles/alex/notes/{standalone}/correct"),
        json!({"kind":"journal", "body":"Walk after test", "reason":"Result was 4.2", "attach_to":src}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{successor}");
    let old = format!("/profiles/alex/notes/{standalone}");
    let (s, predecessor) = get(&a, "sam", &old).await?;
    assert_eq!(s, StatusCode::OK, "{predecessor}");
    assert!(predecessor["status_reason"].is_null(), "{predecessor}");
    assert_eq!(get(&a, "alex", &old).await?.1["status_reason"], "Result was 4.2");
    Ok(())
}

#[tokio::test]
async fn a_measurement_comment_moves_only_to_a_measurement_the_writer_can_see() -> R {
    use ownhealth_core::access::{scope_set, set_grant};
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    let save = |name: &str, value: &str, note: &str| {
        post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({"name": name, "value": value, "unit": "mg/dL",
                   "effective_at": "2026-04-03T08:30:00+02:00", "note": note}),
        )
    };
    let (s, wrong) = save("Synthetic marker", "4.2", "Fasting sample").await?;
    assert_eq!(s, StatusCode::CREATED, "{wrong}");
    let (s, right) = save("Synthetic other marker", "6.1", "").await?;
    assert_eq!(s, StatusCode::CREATED, "{right}");
    let wrong_src = wrong["src"].as_str().expect("observation source");
    let right_src = right["src"].as_str().expect("observation source");
    // A sensitive lab on its own source: the writer below cannot see it.
    let hidden = ObservationIn::from_json(json!({
        "profile_id": profile, "category": "laboratory", "source_kind": "self_reported",
        "printed_name": "Synthetic hidden marker", "printed_value": "3", "alias_group": "synthetic_hidden",
        "derivation_version": "test", "effective_at": "2026-04-03T08:30:00+02:00",
        "sensitivity": ["mental_health"]
    }))?;
    let hidden_src = commit_observation(
        &mut conn,
        &hidden,
        &SrcRef::New(SrcIn::manual(Some(a.family.user("alex")))),
        CommitOptions::new("person"),
    )
    .await?
    .src_id;
    let missing = format!("{wrong_src}-missing");
    set_grant(
        &mut conn,
        a.family.user("sam"),
        profile,
        "caregiver",
        Some(&scope_set(["read:summary", "read:labs"])),
        None,
        None,
    )
    .await?;
    let note: Uuid = sqlx::query_scalar("select id from note where attach_to = $1 and status = 'current'")
        .bind(wrong_src)
        .fetch_one(&mut *conn)
        .await?;

    // Leaving the measurement, a hidden one and a missing one all answer alike and name the field.
    let correct = |id: Uuid, attach_to: Value| {
        let (a, path) = (&a, format!("/profiles/alex/notes/{id}/correct"));
        async move {
            post(
                a,
                "sam",
                &path,
                json!({"kind":"journal", "body":"Fasting sample", "reason":"Wrong result", "attach_to": attach_to}),
            )
            .await
        }
    };
    let mut answers = Vec::new();
    for target in [json!("status"), json!(hidden_src), json!(missing)] {
        let (s, refused) = correct(note, target.clone()).await?;
        assert_eq!(s, StatusCode::NOT_FOUND, "{target} {refused}");
        assert!(refused.to_string().contains("attach_to"), "{refused}");
        answers.push(refused);
    }
    assert!(answers.windows(2).all(|w| w[0] == w[1]), "{answers:?}");
    let (s, unchanged) = get(&a, "alex", &format!("/profiles/alex/notes/{note}")).await?;
    assert_eq!(s, StatusCode::OK, "{unchanged}");
    assert_eq!(unchanged["status"], "current", "{unchanged}");
    assert_eq!(unchanged["attach_to"], wrong_src);

    // A measurement the writer can see is honoured.
    let (s, moved) = correct(note, json!(right_src)).await?;
    assert_eq!(s, StatusCode::CREATED, "{moved}");
    assert_eq!(moved["attach_to"], right_src);
    Ok(())
}

#[tokio::test]
async fn a_new_or_standalone_note_attaches_only_to_a_measurement_the_writer_can_see() -> R {
    use ownhealth_core::access::{scope_set, set_grant};
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    let (s, seen) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Synthetic marker", "value": "4.2", "unit": "mg/dL",
               "effective_at": "2026-04-03T08:30:00+02:00"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{seen}");
    let seen_src = seen["src"].as_str().expect("observation source").to_string();
    // A sensitive lab and an exam row, each on its own source: the writer below sees neither.
    let mut hidden = Vec::new();
    for (category, sensitivity) in [("laboratory", json!(["mental_health"])), ("exam", json!([]))] {
        let row = ObservationIn::from_json(json!({
            "profile_id": profile, "category": category, "source_kind": "self_reported",
            "printed_name": "Synthetic hidden marker", "printed_value": "3", "alias_group": "synthetic_hidden",
            "derivation_version": "test", "effective_at": "2026-04-03T08:30:00+02:00",
            "sensitivity": sensitivity
        }))?;
        let src = commit_observation(
            &mut conn,
            &row,
            &SrcRef::New(SrcIn::manual(Some(a.family.user("alex")))),
            CommitOptions::new("person"),
        )
        .await?
        .src_id;
        hidden.push(src);
    }
    set_grant(
        &mut conn,
        a.family.user("sam"),
        profile,
        "caregiver",
        Some(&scope_set(["read:summary", "read:records", "read:labs"])),
        None,
        None,
    )
    .await?;
    let pool = &a.rt.pool;
    let notes = || async move {
        sqlx::query_scalar::<_, i64>("select count(*) from note where profile_id = $1")
            .bind(profile)
            .fetch_one(pool)
            .await
    };
    let (s, standalone) = post(
        &a,
        "sam",
        "/profiles/alex/notes",
        json!({"kind": "note", "body": "Standalone"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{standalone}");
    let standalone_id = standalone["id"].as_str().expect("note id").to_string();
    let before = notes().await?;

    // A hidden measurement and a missing source answer alike, on a new note and on a correction,
    // and nothing is written.
    let mut answers = Vec::new();
    let targets = [json!(hidden[0]), json!(hidden[1]), json!(format!("{seen_src}-missing"))];
    for target in &targets {
        let (s, refused) = post(
            &a,
            "sam",
            "/profiles/alex/notes",
            json!({"kind": "note", "body": "Probe", "attach_to": target}),
        )
        .await?;
        assert_eq!(s, StatusCode::NOT_FOUND, "add {target} {refused}");
        answers.push(refused);
        let (s, refused) = post(
            &a,
            "sam",
            &format!("/profiles/alex/notes/{standalone_id}/correct"),
            json!({"kind": "note", "body": "Probe", "reason": "Probe", "attach_to": target}),
        )
        .await?;
        assert_eq!(s, StatusCode::NOT_FOUND, "correct {target} {refused}");
        answers.push(refused);
    }
    assert!(answers[0].to_string().contains("attach_to"), "{}", answers[0]);
    assert!(answers.windows(2).all(|w| w[0] == w[1]), "{answers:?}");
    assert_eq!(notes().await?, before, "a refused attachment writes nothing");
    let (s, unchanged) = get(&a, "sam", &format!("/profiles/alex/notes/{standalone_id}")).await?;
    assert_eq!(s, StatusCode::OK, "{unchanged}");
    assert_eq!(unchanged["status"], "current", "{unchanged}");
    assert!(unchanged["attach_to"].is_null(), "{unchanged}");

    // A measurement the writer can see, and the status anchor, are honoured.
    for target in [json!(seen_src), json!("status")] {
        let (s, added) = post(
            &a,
            "sam",
            "/profiles/alex/notes",
            json!({"kind": "note", "body": "Kept", "attach_to": target}),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{added}");
        assert_eq!(added["attach_to"], target);
    }
    let (s, moved) = post(
        &a,
        "sam",
        &format!("/profiles/alex/notes/{standalone_id}/correct"),
        json!({"kind": "note", "body": "Standalone", "reason": "Belongs to the result", "attach_to": seen_src}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{moved}");
    assert_eq!(moved["attach_to"], json!(seen_src));
    Ok(())
}

#[tokio::test]
async fn manual_unknown_loinc_keeps_the_supplied_code_unmapped() -> R {
    let a = app().await?;
    let (status, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Glucose", "value": "97", "unit": "mg/dL", "loinc": "99999-9", "effective_at": "2026-06-01"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_ne!(out["alias_group"], "glucose");
    assert_eq!(out["checks"][0]["reason"], "loinc_unknown");
    let (code, fhir): (String, Value) = sqlx::query_as("select loinc, fhir from observation where profile_id = $1")
        .bind(a.family.profile("alex"))
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(code, "99999-9");
    assert_eq!(fhir["code"]["coding"][0]["code"], code);
    Ok(())
}

/// A dose number is 1 to 99 or absent, on add and on correction. A row stored before the rule with
/// another number shows no dose and has to be fixed by its next correction.
#[tokio::test]
async fn a_vaccine_dose_number_is_one_to_ninety_nine_or_empty() -> R {
    let a = app().await?;
    let uri = "/profiles/lucia/records/immunization";
    let shot = |dose: Value| json!({"vaccine": "Synthetic flu", "occurred": "2025-10-01", "dose_number": dose});
    for bad in [json!(-1), json!(0), json!(100)] {
        let (s, body) = post(&a, "alex", uri, shot(bad.clone())).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert!(body.to_string().contains("dose_number"), "{bad}: {body}");
    }
    let (s, none) = post(&a, "alex", uri, shot(Value::Null)).await?;
    assert_eq!(s, StatusCode::CREATED, "{none}");
    let (s, first) = post(&a, "alex", uri, shot(json!(1))).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let id = first["id"].as_str().unwrap_or_default().to_string();
    let (s, body) = post(
        &a,
        "alex",
        &format!("{uri}/{id}/correct"),
        json!({"vaccine": "Synthetic flu", "dose_number": -1, "reason": "typo"}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Insert a legacy row before installing the real constraint. Clinical rows are immutable.
    sqlx::query("alter table immunization drop constraint if exists immunization_dose_number_range")
        .execute(&a.rt.pool)
        .await?;
    let insert = "insert into immunization (profile_id, vaccine, occurred, src_id, fhir, dose_number) \
                  select profile_id, vaccine, occurred, src_id, fhir, $2 from immunization where id = $1 \
                  returning id";
    let first_id = Uuid::parse_str(&id)?;
    let id: Uuid = sqlx::query_scalar(sqlx::AssertSqlSafe(insert))
        .bind(first_id)
        .bind(-1)
        .fetch_one(&a.rt.pool)
        .await?;
    sqlx::query(include_str!("../../../../migrations/1660_immunization_dose_number.sql"))
        .execute(&a.rt.pool)
        .await?;
    let (s, legacy) = get(&a, "alex", &format!("{uri}/{id}")).await?;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(legacy["detail"]["dose_number"], Value::Null);
    assert_eq!(legacy["detail"]["dose_number_invalid"], true);
    let (s, timeline) = get(&a, "alex", "/profiles/lucia/timeline?types=vaccine&lang=en").await?;
    assert_eq!(s, StatusCode::OK, "{timeline}");
    assert!(timeline.to_string().contains("#1"), "{timeline}");
    assert!(!timeline.to_string().contains("#-1"), "{timeline}");
    let refused = sqlx::query(sqlx::AssertSqlSafe(insert))
        .bind(first_id)
        .bind(0)
        .execute(&a.rt.pool)
        .await
        .expect_err("invalid dose");
    assert_eq!(
        refused.as_database_error().and_then(|e| e.constraint()),
        Some("immunization_dose_number_range")
    );
    // the next correction gives it a valid number
    let (s, body) = post(
        &a,
        "alex",
        &format!("{uri}/{id}/correct"),
        json!({"vaccine": "Synthetic flu", "dose_number": 2, "reason": "fixed"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert_eq!(body["detail"]["dose_number"], 2);
    Ok(())
}
